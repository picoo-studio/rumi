use std::collections::{hash_map::DefaultHasher, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{canvas, Block, BorderType, Clear, Paragraph, Wrap},
    Frame,
};
use rumi_core::protocol::{
    ClientMsg, ReflectionFinding, RuminationKind, RuminationLink, RuminationTerm,
};
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::UiState;
use crate::client::theme::Palette;
use crate::ruminations::{self, Cloud, ACTIVE_CLOUD, LABEL_MAX, REFLECTION};

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    cloud: Cloud,
    findings: Vec<ReflectionFinding>,
    seed: Vec<RuminationTerm>,
    topics: String,
    terms: Vec<RuminationTerm>,
    focused: usize,
    slots: [Option<usize>; 2],
    hits: Vec<(usize, Rect)>,
    actions: Vec<(Action, Rect)>,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Primary,
    Add,
    Reflect,
    Remove,
    Undo,
    Close,
}

impl State {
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
            .seed
            .iter()
            .filter(|term| term.kind != RuminationKind::Keyword)
            .chain(self.cloud.links.iter().map(|link| &link.term))
            .chain(&self.cloud.terms)
            .chain(&self.seed)
            .filter(|term| {
                let key = term.label.to_lowercase();
                (term.kind == RuminationKind::Reflection
                    || !self.cloud.removed_labels.contains(&key))
                    && seen.insert(key)
            })
            .cloned()
            .collect();
        self.topics = self
            .seed
            .iter()
            .filter(|term| {
                term.kind == RuminationKind::Keyword
                    && !self
                        .cloud
                        .removed_labels
                        .contains(&term.label.to_lowercase())
            })
            .take(4)
            .map(|term| term.label.as_str())
            .collect::<Vec<_>>()
            .join(" / ");
        let index = |term: RuminationTerm| self.terms.iter().position(|t| t.label == term.label);
        self.focused = focused.and_then(index).unwrap_or_default();
        let [a, b] = slots.map(|slot| slot.and_then(index));
        self.slots = if a.is_none() { [b, None] } else { [a, b] };
        self.hits.clear();
    }

    fn pending(&self) -> bool {
        matches!(
            self.draft.as_ref().map(|draft| &draft.state),
            Some(DraftState::Pending(_))
        )
    }

    fn preview(&self) -> Option<&RuminationLink> {
        match &self.draft.as_ref()?.state {
            DraftState::Ready(link) => Some(link),
            DraftState::Pending(_) => None,
        }
    }

    fn can_remove(&self) -> bool {
        self.adding.is_none()
            && self.draft.is_none()
            && self
                .terms
                .get(self.focused)
                .is_some_and(|term| term.kind != RuminationKind::Reflection)
    }

    fn finding_source(&self) -> Option<&str> {
        let term = self.terms.get(self.focused)?;
        (self.adding.is_none() && self.draft.is_none() && term.kind == RuminationKind::Finding)
            .then_some(term.source.as_str())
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
                self.status.clear();
            }
            Err(error) => {
                self.draft = None;
                self.status = error;
            }
        }
    }

    pub(super) fn disconnected(&mut self) {
        self.findings.clear();
        if self
            .seed
            .iter()
            .any(|term| term.kind == RuminationKind::Finding)
        {
            self.seed
                .retain(|term| term.kind != RuminationKind::Finding);
            self.rebuild();
        }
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

pub(super) fn toggle(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    if ui.rumination.open {
        ui.rumination.open = false;
    } else {
        open(ui, net);
    }
}

fn open(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let data = crate::data_dir();
    ui.rumination.open = true;
    if ui.rumination.draft.is_none() && ui.rumination.adding.is_none() {
        if ui.rumination.cloud.name.is_empty() {
            ui.rumination.cloud.name = ACTIVE_CLOUD.into();
        }
        match data.map(|data| ruminations::open(data, ACTIVE_CLOUD)) {
            Some(Ok(cloud)) => ui.rumination.cloud = cloud,
            Some(Err(error)) => ui.rumination.status = error,
            None => ui.rumination.status = "找不到本机数据目录；暂不能保存或移除词条".into(),
        }
        ui.dictionary.refresh_from_data_dir(data, ui.note_links);
        rebuild_activity(ui);
    }
    if let Some(net) = net {
        if net.try_send(ClientMsg::Tasks).is_err() {
            ui.rumination.status = "任务列表刷新请求未发出".into();
        }
        if net.try_send(ClientMsg::ReflectionFindings).is_err() {
            ui.rumination.status = "反思线索请求未发出".into();
        }
    }
}

pub(super) fn receive_findings(ui: &mut UiState, result: Result<Vec<ReflectionFinding>, String>) {
    match result {
        Ok(findings) => {
            ui.rumination.findings = findings;
            refresh(ui);
        }
        Err(error) => ui.rumination.status = format!("读取反思线索失败：{error}"),
    }
}

pub(super) fn open_finding_source(ui: &mut UiState) -> bool {
    let Some(id) = ui.rumination.finding_source().map(str::to_owned) else {
        return false;
    };
    if !ui.tasks.records().iter().any(|task| task.id == id) {
        ui.rumination.status = format!("任务 {id} 未在当前列表中");
        return true;
    }
    ui.rumination.open = false;
    super::tasks::open_task(ui, &id);
    true
}

pub(super) fn refresh(ui: &mut UiState) {
    if !ui.rumination.open
        || ui.rumination.draft.is_some()
        || ui.rumination.adding.is_some()
        || ui
            .rumination
            .slots
            .iter()
            .flatten()
            .any(|&i| ui.rumination.terms[i].kind != RuminationKind::Reflection)
    {
        return;
    }
    rebuild_activity(ui);
}

fn rebuild_activity(ui: &mut UiState) {
    let mut seed = super::rumination_material::collect(ui, rumi_core::protocol::now_ms());
    seed.splice(
        0..0,
        ui.rumination.findings.iter().map(|finding| {
            let revisit = finding
                .revisits_task
                .as_ref()
                .map_or_else(String::new, |id| format!("\n回看：{id}"));
            RuminationTerm {
                label: format!("发现 · {}", finding.label),
                source: finding.task_id.clone(),
                excerpt: format!(
                    "反问：{}\n观察：{}\n原文：{}\n建议：{}{revisit}",
                    finding.question, finding.observation, finding.evidence, finding.next_step
                ),
                kind: RuminationKind::Finding,
            }
        }),
    );
    seed.insert(
        0,
        RuminationTerm {
            kind: RuminationKind::Reflection,
            label: REFLECTION.into(),
            source: "常驻词".into(),
            excerpt: "选一个任务、笔记、对话或执行器，复盘一条具体观察和改进。".into(),
        },
    );
    ui.rumination.seed = seed;
    ui.rumination.rebuild();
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
        KeyCode::Esc => action(state, Action::Close, net),
        KeyCode::Char(' ') if state.draft.is_none() => state.select(),
        KeyCode::Char('+') => action(state, Action::Add, net),
        KeyCode::Char('r') if key.modifiers.is_empty() => action(state, Action::Reflect, net),
        KeyCode::Backspace => action(state, Action::Undo, net),
        KeyCode::Delete if key.kind == KeyEventKind::Press => action(state, Action::Remove, net),
        KeyCode::Up | KeyCode::Char('k') if state.preview().is_some() => {
            state.scroll = state.scroll.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if state.preview().is_some() => {
            state.scroll = state.scroll.saturating_add(1);
        }
        KeyCode::Left | KeyCode::Char('h') => navigate(state, -1, 0),
        KeyCode::Right | KeyCode::Char('l') => navigate(state, 1, 0),
        KeyCode::Up | KeyCode::Char('k') => navigate(state, 0, -1),
        KeyCode::Down | KeyCode::Char('j') => navigate(state, 0, 1),
        KeyCode::Tab => move_focus(state, 1),
        KeyCode::BackTab => move_focus(state, -1),
        KeyCode::PageUp => state.scroll = state.scroll.saturating_sub(5),
        KeyCode::PageDown => state.scroll = state.scroll.saturating_add(5),
        KeyCode::Enter if key.kind == KeyEventKind::Press => action(state, Action::Primary, net),
        KeyCode::Char('s') => save(state, crate::data_dir()),
        _ => {}
    }
}

fn action(state: &mut State, act: Action, net: Option<&mpsc::Sender<ClientMsg>>) {
    if act == Action::Close {
        if state.adding.take().is_none() {
            state.open = false;
        }
        return;
    }
    if state.pending() || state.adding.is_some() {
        return;
    }
    match act {
        Action::Close => unreachable!(),
        Action::Add if state.preview().is_none() => state.adding = Some(String::new()),
        Action::Add => {}
        Action::Reflect if state.draft.is_none() => {
            if let Some(index) = state
                .terms
                .iter()
                .position(|term| term.kind == RuminationKind::Reflection)
            {
                state.slots = [Some(index), None];
                if !state.terms[state.focused].kind.is_object() {
                    if let Some(object) = state.terms.iter().position(|term| term.kind.is_object())
                    {
                        state.focused = object;
                    }
                }
                state.status = "选一个任务、笔记、对话或执行器".into();
            }
        }
        Action::Reflect => {}
        Action::Remove => remove_focused(state, crate::data_dir()),
        Action::Undo => {
            state.draft = None;
            if state.slots[1].take().is_none() {
                state.slots[0] = None;
            }
            state.status.clear();
        }
        Action::Primary if state.preview().is_some() => save(state, crate::data_dir()),
        Action::Primary if state.terms.is_empty() => state.adding = Some(String::new()),
        Action::Primary => {
            if state.slots == [Some(state.focused), None] {
                state.status = "请选择另一个词；退格可撤回 A".into();
                return;
            }
            if state.slots[1].is_none() {
                state.select();
            }
            if let [Some(a), Some(b)] = state.slots {
                collide(state, a, b, net);
            } else if state.slots[0].is_some() {
                move_focus(state, 1);
            }
        }
    }
}

fn remove_focused(state: &mut State, data: Option<&std::path::Path>) {
    if !state.can_remove() {
        return;
    }
    let index = state.focused;
    let label = &state.terms[index].label;
    let result = data
        .ok_or_else(|| "找不到本机数据目录".into())
        .and_then(|data| ruminations::remove_term(data, &state.cloud.name, label));
    match result {
        Ok(cloud) => {
            state.status = format!("「{label}」已移出此云，源笔记保留");
            state.cloud = cloud;
            state.rebuild();
            state.focused = index.min(state.terms.len().saturating_sub(1));
            state.actions.clear();
        }
        Err(error) => state.status = error,
    }
}

fn collide(state: &mut State, a: usize, b: usize, net: Option<&mpsc::Sender<ClientMsg>>) {
    let pair = [state.terms[a].clone(), state.terms[b].clone()];
    if let Err(error) = ruminations::validate_pair(&pair) {
        state.slots[1] = None;
        state.status = error;
        return;
    }
    let Some(net) = net else {
        state.status = "尚未连上 Hub".into();
        return;
    };
    let id = format!("{}-{}", std::process::id(), rumi_core::protocol::nid());
    if net
        .try_send(ClientMsg::Ruminate {
            id: id.clone(),
            goal: String::new(),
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
    state.status.clear();
}

fn save(state: &mut State, data: Option<&std::path::Path>) {
    let Some(Draft {
        id,
        pair,
        state: DraftState::Ready(link),
    }) = &state.draft
    else {
        return;
    };
    let label = link.label.clone();
    let saved = data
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
            state.status = format!("「{label}」已写入笔记并回流");
        }
        Err(error) => state.status = error,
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

pub(super) fn mouse(state: &mut State, mouse: MouseEvent, net: Option<&mpsc::Sender<ClientMsg>>) {
    match mouse.kind {
        MouseEventKind::Up(MouseButton::Left) => {
            let point = ratatui::layout::Position::new(mouse.column, mouse.row);
            if let Some((act, _)) = state.actions.iter().find(|(_, rect)| rect.contains(point)) {
                if *act == Action::Primary && state.adding.is_some() {
                    key(
                        state,
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        net,
                    );
                } else {
                    action(state, *act, net);
                }
            } else if state.draft.is_none() && state.adding.is_none() {
                if let Some((id, _)) = state.hits.iter().find(|(_, rect)| rect.contains(point)) {
                    state.focused = *id;
                    if state.slots[1].is_some() {
                        state.slots[1] = None;
                    }
                    action(state, Action::Primary, net);
                }
            }
        }
        MouseEventKind::ScrollUp if state.preview().is_some() => {
            state.scroll = state.scroll.saturating_sub(3)
        }
        MouseEventKind::ScrollDown if state.preview().is_some() => {
            state.scroll = state.scroll.saturating_add(3)
        }
        _ => {}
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
    let cols = (area.width / 20).max(1);
    let spacing = if area.height >= 12 {
        4
    } else if area.height >= 6 {
        3
    } else {
        1
    };
    let page_size = usize::from(cols) * usize::from(area.height / spacing);
    let start = state.focused / page_size * page_size;
    let visible = state.terms.len().saturating_sub(start).min(page_size);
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
            let slot = ((2 * (i - start) + 1) * page_size / (2 * visible)) as u16;
            let row = slot / cols;
            let col = (slot % cols + row % cols) % cols;
            let label = clips(&term.label, cell.saturating_sub(5).max(1));
            let width = label.width().max(1) as u16;
            let spare = cell.saturating_sub(width);
            let scatter = hash.finish();
            let gutter = spare.min(2);
            let offset = gutter + (scatter % u64::from(spare - gutter + 1)) as u16;
            let x = area.x + col * cell + offset;
            let y = area.y + row * spacing + ((scatter >> 32) % u64::from(spacing)) as u16;
            (i, Rect::new(x, y, width, 1), label)
        })
        .collect()
}

pub(super) fn draw(frame: &mut Frame, state: &mut State, palette: Palette) {
    state.hits.clear();
    state.actions.clear();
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
        .border_style(Style::default().fg(palette.rule))
        .title(Line::from(vec![
            Span::styled(
                " ◈ 思考云 ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" / {} ", state.cloud.name),
                Style::default().fg(palette.body),
            ),
        ]));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    if inside.height < 6 || inside.width < 5 {
        frame.render_widget(Paragraph::new("放大窗口 · Esc 返回"), inside);
        return;
    }
    let inner = if inside.width >= 44 {
        Rect::new(inside.x + 2, inside.y, inside.width - 4, inside.height)
    } else {
        inside
    };
    let goal_height = if inner.height >= 12 { 2 } else { 1 };
    let goal = Rect::new(inner.x, inner.y, inner.width, goal_height);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("近期线索  ", Style::default().fg(palette.accent)),
            Span::styled(
                if state.topics.is_empty() {
                    "没有预设目标，选两项开始"
                } else {
                    &state.topics
                },
                Style::default().fg(palette.summary),
            ),
        ]))
        .wrap(Wrap { trim: false }),
        goal,
    );

    let dock_height = if inner.height >= 9 { 4 } else { 3 };
    let stage = Rect::new(
        inner.x,
        goal.bottom(),
        inner.width,
        inner.height - goal_height - dock_height,
    );
    let dock = Rect::new(inner.x, stage.bottom(), inner.width, dock_height);
    if stage.width >= 78 {
        let side = (stage.width / 3).clamp(28, 42);
        let map = Rect::new(stage.x, stage.y, stage.width - side - 1, stage.height);
        draw_map(frame, state, map, palette);
        let right = Rect::new(map.right() + 1, stage.y, side, stage.height);
        draw_details(frame, state, right, palette);
    } else if state.preview().is_some() || state.adding.is_some() {
        draw_details(frame, state, stage, palette);
    } else {
        draw_map(frame, state, stage, palette);
    }
    draw_dock(frame, state, dock, palette);
}

fn draw_map(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    let bounds = if area.height >= 9 && area.width >= 30 {
        draw_line(
            frame,
            Rect::new(area.x, area.y, area.width, 1),
            format!(
                "星图    {:02} 词  /  {:02} 联结",
                state.terms.len(),
                state.cloud.links.len()
            ),
            palette.dim,
        );
        Rect::new(area.x, area.y + 1, area.width, area.height - 1)
    } else {
        area
    };
    let labels = labels(state, bounds);
    state.hits = labels
        .iter()
        .map(|(id, rect, _)| {
            let left = rect.x.saturating_sub(1).max(bounds.x);
            (*id, Rect::new(left, rect.y, rect.right() - left, 1))
        })
        .collect();
    let width = f64::from(bounds.width * 2 - 1);
    let height = f64::from(bounds.height * 4 - 1);
    let point = |rect: Rect| {
        (
            f64::from((rect.x - bounds.x) * 2).max(2.) - 2.,
            height - f64::from((rect.y - bounds.y) * 4 + 1),
        )
    };
    let find = |id: usize| {
        labels
            .iter()
            .find(|(idx, _, _)| *idx == id)
            .map(|(_, rect, _)| point(*rect))
    };
    let slot_point = |slot: usize| {
        let id = state.slots[slot]?;
        Some(find(id).unwrap_or_else(|| (if slot == 0 { 1. } else { width - 1. }, 1.)))
    };
    let mut hot = HashSet::new();
    let label_points: std::collections::HashMap<_, _> = labels
        .iter()
        .map(|(id, rect, _)| (state.terms[*id].label.as_str(), point(*rect)))
        .collect();
    let mut edges = Vec::new();
    for saved in &state.cloud.links {
        hot.insert(saved.term.label.as_str());
        for input in &saved.inputs {
            hot.insert(input.as_str());
            if let (Some(a), Some(b)) = (
                label_points.get(saved.term.label.as_str()),
                label_points.get(input.as_str()),
            ) {
                edges.push((*a, *b));
            }
        }
    }
    frame.render_widget(
        canvas::Canvas::default()
            .marker(Marker::Braille)
            .x_bounds([0., width])
            .y_bounds([0., height])
            .paint(|ctx| {
                let stars: Vec<_> = (0..(bounds.width as usize * bounds.height as usize / 5)
                    .min(260))
                    .map(|i| {
                        (
                            f64::from((i as u32 * 73 + 29) % 509) / 509. * width,
                            f64::from((i as u32 * 137 + 41) % 503) / 503. * height,
                        )
                    })
                    .collect();
                ctx.draw(&canvas::Points {
                    coords: &stars,
                    color: palette.dim,
                });
                if bounds.width >= 22 && bounds.height >= 6 {
                    for (radius, offset) in [(0.34, 0.32), (0.46, 0.55)] {
                        let orbit: Vec<_> = (0..110)
                            .step_by(2)
                            .map(|i| {
                                let t = f64::from(i) / 110. * std::f64::consts::TAU;
                                (
                                    width * (0.5 + radius * t.cos()),
                                    height * (offset + 0.17 * t.sin() + 0.105 * t.cos()),
                                )
                            })
                            .collect();
                        ctx.draw(&canvas::Points {
                            coords: &orbit,
                            color: palette.dim,
                        });
                    }
                }
                ctx.layer();
                for (a, b) in &edges {
                    thread(ctx, *a, *b, palette.rule);
                }
                if let (Some(a), Some(b)) = (slot_point(0), slot_point(1)) {
                    thread(ctx, a, b, palette.peer);
                    if let Some(DraftState::Pending(since)) =
                        state.draft.as_ref().map(|draft| &draft.state)
                    {
                        let t = (since.elapsed().as_millis() % 1050) as f64 / 1050.;
                        let (x, y) = arc(a, b, t);
                        ctx.draw(&canvas::Points {
                            coords: &[(x, y), (x + 1., y), (x, y + 1.)],
                            color: palette.self_corner,
                        });
                    }
                }
                ctx.layer();
                for (id, rect, _) in &labels {
                    let (x, y) = point(*rect);
                    let color = if state.slots[0] == Some(*id) {
                        palette.accent
                    } else if state.slots[1] == Some(*id) {
                        palette.peer
                    } else if state.focused == *id {
                        palette.self_corner
                    } else if hot.contains(state.terms[*id].label.as_str()) {
                        palette.gold
                    } else {
                        palette.summary
                    };
                    let core = [(x, y), (x + 1., y)];
                    let flare = [
                        (x - 1., y),
                        (x, y - 1.),
                        (x + 1., y),
                        (x, y),
                        (x, y + 1.),
                        (x, y + 2.),
                    ];
                    ctx.draw(&canvas::Points {
                        coords: if state.focused == *id || state.slots.contains(&Some(*id)) {
                            &flare
                        } else {
                            &core
                        },
                        color,
                    });
                }
            }),
        bounds,
    );
    for (id, rect, label) in labels {
        let mut style = Style::default().fg(if state.slots[0] == Some(id) {
            palette.accent
        } else if state.slots[1] == Some(id) {
            palette.peer
        } else if hot.contains(state.terms[id].label.as_str()) {
            palette.gold
        } else {
            palette.body
        });
        if state.slots.contains(&Some(id)) {
            style = style.add_modifier(Modifier::BOLD);
        }
        if state.focused == id {
            style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
        frame.render_widget(Paragraph::new(label).style(style), rect);
    }
    if state.terms.is_empty() && bounds.height >= 3 {
        frame.render_widget(
            Paragraph::new("这片星图还没有词")
                .alignment(Alignment::Center)
                .style(Style::default().fg(palette.summary)),
            Rect::new(bounds.x, bounds.y + bounds.height / 2, bounds.width, 1),
        );
    }
}

fn arc(a: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    let lift = ((b.0 - a.0).abs() * 0.18).clamp(3., 12.);
    let bend = if (a.1 + b.1) / 2. > lift { -lift } else { lift };
    (
        a.0 + (b.0 - a.0) * t,
        a.1 + (b.1 - a.1) * t + bend * 4. * t * (1. - t),
    )
}

fn thread(ctx: &mut canvas::Context<'_>, a: (f64, f64), b: (f64, f64), color: Color) {
    let mut prev = a;
    for i in 1..=16 {
        let next = arc(a, b, f64::from(i) / 16.);
        ctx.draw(&canvas::Line {
            x1: prev.0,
            y1: prev.1,
            x2: next.0,
            y2: next.1,
            color,
        });
        prev = next;
    }
}

fn draw_details(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.dim))
        .title(if state.preview().is_some() {
            " 新联结 "
        } else {
            " 观测台 "
        });
    let body = if area.height >= 5 {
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
    if let Some(input) = &state.adding {
        draw_line(frame, body, format!("新词   {input}▏"), palette.body);
        return;
    }
    let mut lines = Vec::new();
    if let Some(link) = state.preview() {
        lines.push(Line::styled(
            link.label.clone(),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "私密预览 · 模型联想，未核实",
            Style::default().fg(palette.dim),
        ));
        lines.push(Line::default());
        for line in link.insight.lines() {
            lines.extend(
                super::paint::wrap_spans(vec![Span::raw(line.to_owned())], usize::from(body.width))
                    .into_iter()
                    .map(Line::from),
            );
        }
        state.scroll = state
            .scroll
            .min(lines.len().saturating_sub(usize::from(body.height)) as u16);
    } else if let Some(term) = state.terms.get(state.focused) {
        lines.push(Line::styled(
            term.label.clone(),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            term.source.clone(),
            Style::default().fg(palette.dim),
        ));
        if !term.excerpt.is_empty() {
            lines.push(Line::default());
            lines.extend(term.excerpt.lines().map(|line| Line::raw(line.to_owned())));
        }
    } else {
        lines.push(Line::raw("从一个词开始"));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(palette.body))
            .wrap(Wrap { trim: false })
            .scroll((state.scroll, 0)),
        body,
    );
}

fn draw_line(frame: &mut Frame, area: Rect, text: String, color: Color) {
    frame.render_widget(Paragraph::new(text).style(Style::default().fg(color)), area);
}

fn draw_dock(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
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
    let half = area.width / 2;
    for (i, (x, w, color)) in [
        (area.x, half, palette.accent),
        (area.x + half, area.width - half, palette.peer),
    ]
    .into_iter()
    .enumerate()
    {
        let label = state.slots[i]
            .map(|idx| state.terms[idx].label.as_str())
            .unwrap_or("—");
        let tag = if i == 0 { "A" } else { "B" };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {tag} "),
                    Style::default()
                        .fg(color)
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ),
                Span::styled(format!("  {label}"), Style::default().fg(palette.body)),
            ])),
            Rect::new(x, y, w, 1),
        );
    }
    y += 1;
    let status = if !state.status.is_empty() {
        state.status.as_str()
    } else if state.adding.is_some() {
        "输入词条 · Esc 取消"
    } else if state.pending() {
        "正在碰撞，退出抽屉也会继续"
    } else if state.preview().is_some() {
        "↑↓ 滚动预览 · 退格换词"
    } else if state.terms.is_empty() {
        "添加两个词，碰撞出一条新联结"
    } else if state.finding_source().is_some() {
        "o 打开来源任务 · 回车选词 · Del 移除"
    } else {
        "方向键／点击选词 · Del 移除"
    };
    draw_line(
        frame,
        Rect::new(area.x, y, area.width, 1),
        status.into(),
        palette.summary,
    );
    y += 1;
    let primary = if state.adding.is_some() {
        "加入"
    } else if state.preview().is_some() {
        "保存笔记"
    } else if state.pending() {
        "碰撞中…"
    } else if state.terms.is_empty() {
        "添加第一个词"
    } else if state.slots[1].is_some() {
        "碰撞"
    } else if state.slots[0].is_some() {
        "选 B 并碰撞"
    } else {
        "选作 A"
    };
    let primary_text = format!(" Enter  {primary} ");
    let mut x = area.x;
    for (act, label) in [
        (Action::Primary, primary_text.as_str()),
        (Action::Reflect, " r 反思 "),
        (Action::Add, " + 加词 "),
        (Action::Remove, " Del 移除 "),
        (Action::Undo, " ↶ 撤回 "),
        (Action::Close, " Esc 返回 "),
    ] {
        if (act == Action::Add && (state.adding.is_some() || state.draft.is_some()))
            || (act == Action::Reflect
                && (state.adding.is_some()
                    || state.draft.is_some()
                    || !state
                        .terms
                        .iter()
                        .any(|term| term.kind == RuminationKind::Reflection)))
            || (act == Action::Remove && !state.can_remove())
            || (act == Action::Undo
                && (state.adding.is_some() || state.pending() || state.slots[0].is_none()))
        {
            continue;
        }
        let width = label.width() as u16;
        if x + width > area.right() {
            break;
        }
        let rect = Rect::new(x, y, width, 1);
        let style = if act == Action::Primary && !state.pending() {
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(palette.dim)
        };
        frame.render_widget(Paragraph::new(label).style(style), rect);
        state.actions.push((act, rect));
        x += width + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::theme::{ColorLevel, ThemeKind};

    fn palette() -> Palette {
        Palette::resolve(ThemeKind::Color, ColorLevel::TrueColor)
    }

    fn fixture() -> State {
        State {
            open: true,
            terms: ["词条甲", "long mixed 中英 term", "词条丙"]
                .map(|label| RuminationTerm {
                    label: label.into(),
                    source: "测试".into(),
                    excerpt: String::new(),
                    kind: RuminationKind::Keyword,
                })
                .into(),
            ..State::default()
        }
    }

    #[test]
    fn finding_in_cloud_keeps_the_quote_and_opens_its_completed_source_task() {
        use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
        let data =
            std::env::temp_dir().join(format!("reflection-cloud-{}", rumi_core::protocol::nid()));
        task::save(
            &data,
            &TaskRecord {
                id: "card".into(),
                scope: "room".into(),
                goal: "读卡".into(),
                source: TaskSource {
                    from: "tester".into(),
                    ..TaskSource::default()
                },
                status: TaskStatus::Done,
                ..TaskRecord::default()
            },
        )
        .unwrap();
        let mut ui = super::super::state::bare("tester");
        ui.tasks.sync(task::view(&data, &[], "tester"));
        ui.rumination.open = true;
        super::super::net_apply::apply_server(
            &mut ui,
            rumi_core::protocol::ServerMsg::ReflectionFindings {
                result: Ok(vec![ReflectionFinding {
                    task_id: "card".into(),
                    question: "是否绕路？".into(),
                    label: "直读".into(),
                    observation: "没有经过队列".into(),
                    evidence: "读取了快照".into(),
                    next_step: "保留直读路径".into(),
                    revisits_task: None,
                }]),
            },
        );
        let state = &mut ui.rumination;
        state.focused = state
            .terms
            .iter()
            .position(|term| term.kind == RuminationKind::Finding)
            .unwrap();
        assert!(state.terms[state.focused]
            .excerpt
            .contains("原文：读取了快照"));
        assert!(open_finding_source(&mut ui));
        assert!(!ui.rumination.open);
        assert_eq!(ui.tasks.selected_task().unwrap().id, "card");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn reflection_waits_for_an_object_before_submitting() {
        let mut ui = super::super::state::bare("tester");
        ui.agents.push("runner".into());
        let state = &mut ui.rumination;
        state.open = true;
        state.cloud.removed_labels.insert(REFLECTION.into());
        refresh(&mut ui);
        let state = &mut ui.rumination;
        assert_eq!(state.terms[0].kind, RuminationKind::Reflection);
        assert!(!state.can_remove());
        let (tx, mut rx) = mpsc::channel(4);
        key(
            state,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(rx.try_recv().is_err());
        key(
            state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(
            matches!(rx.try_recv(), Ok(ClientMsg::Ruminate { goal, pair, .. })
            if goal.is_empty() && pair[0].kind == RuminationKind::Reflection
                && pair[1].kind == RuminationKind::Executor && pair[1].source == "runner")
        );
    }

    #[test]
    fn resize_keeps_focus_slots_and_non_overlapping_labels() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut state = fixture();
        state.select();
        state.focused = 1;
        state.select();
        let mut terminal = Terminal::new(TestBackend::new(62, 16)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        assert!(state.hits.iter().any(|(i, _)| *i == state.focused));
        terminal.backend_mut().resize(10, 10);
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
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
    fn keyboard_and_mouse_pick_two_words_then_send_exactly_one_collision() {
        use ratatui::{backend::TestBackend, Terminal};
        for click in [false, true] {
            let mut state = fixture();
            let (tx, mut rx) = mpsc::channel(4);
            let mut terminal = Terminal::new(TestBackend::new(108, 27)).unwrap();
            let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            for idx in [0, 1] {
                terminal
                    .draw(|frame| draw(frame, &mut state, palette()))
                    .unwrap();
                if click {
                    let (_, rect) = state.hits.iter().find(|(id, _)| *id == idx).unwrap();
                    let event = MouseEvent {
                        kind: MouseEventKind::Up(MouseButton::Left),
                        column: rect.x,
                        row: rect.y,
                        modifiers: KeyModifiers::NONE,
                    };
                    mouse(&mut state, event, Some(&tx));
                } else {
                    key(&mut state, enter, Some(&tx));
                }
                if idx == 0 {
                    assert!(rx.try_recv().is_err());
                }
            }
            assert!(matches!(rx.try_recv(), Ok(ClientMsg::Ruminate { pair, .. })
                        if pair[0].label == state.terms[0].label && pair[1].label == state.terms[1].label));
            key(&mut state, enter, Some(&tx));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn starfield_has_braille_outside_label_rectangles_and_preview_fits_narrow_terminal() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut state = fixture();
        state.slots = [Some(0), Some(1)];
        let mut terminal = Terminal::new(TestBackend::new(108, 27)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        let canvas_cells = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .filter(|cell| {
                cell.symbol()
                    .chars()
                    .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
            })
            .count();
        assert!(canvas_cells > 100, "only {canvas_cells} Braille cells");

        terminal.backend_mut().resize(44, 13);
        state.draft = Some(Draft {
            id: "done".into(),
            pair: [state.terms[0].clone(), state.terms[1].clone()],
            state: DraftState::Ready(RuminationLink {
                label: "试验联结".into(),
                insight: "结果正文".into(),
            }),
        });
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("结 果 正 文"));
        assert!(state.actions.iter().any(|(act, _)| *act == Action::Primary));
    }
    #[test]
    fn removing_a_selected_dictionary_word_persists_and_promotes_the_other_slot() {
        use ratatui::{backend::TestBackend, Terminal};
        let data =
            std::env::temp_dir().join(format!("rumination-remove-{}", rumi_core::protocol::nid()));
        let mut state = fixture();
        state.cloud = ruminations::open(&data, "测试云").unwrap();
        state.seed = state.terms.clone();
        let removed = state.seed[0].label.clone();
        let kept = state.seed[1].label.clone();
        state.slots = [Some(0), Some(1)];
        let mut terminal = Terminal::new(TestBackend::new(108, 27)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        assert!(state.actions.iter().any(|(act, _)| *act == Action::Remove));

        remove_focused(&mut state, Some(&data));
        let [Some(a), None] = state.slots else {
            panic!("remaining B should move to A");
        };
        assert_eq!(state.terms[a].label, kept);
        state.cloud = ruminations::open(&data, "测试云").unwrap();
        state.rebuild();
        assert!(!state.terms.iter().any(|term| term.label == removed));
        state.cloud = ruminations::add_term(&data, "测试云", &removed).unwrap();
        state.rebuild();
        assert!(state.terms.iter().any(|term| term.label == removed));
        std::fs::remove_dir_all(&data).unwrap();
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
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        key(&mut state, repeat, None);
        assert_eq!(state.preview().unwrap().label, "联结");
        assert!(state.status.is_empty());
    }
}
