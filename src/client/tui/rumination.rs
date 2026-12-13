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
    widgets::{canvas, Block, BorderType, Clear, Padding, Paragraph, Wrap},
    Frame,
};
use rumi_core::protocol::{ClientMsg, RuminationKind, RuminationLink, RuminationTerm};
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::UiState;
use crate::client::theme::Palette;
use crate::ruminations::{self, Cloud, ACTIVE_CLOUD, LABEL_MAX, REFLECTION, TEMPLATE_MAX};

const PADDING: u16 = 2;

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    cloud: Cloud,
    seed: Vec<RuminationTerm>,
    topics: String,
    terms: Vec<RuminationTerm>,
    focused: usize,
    slots: [Option<usize>; 2],
    hits: Vec<(usize, Rect)>,
    actions: Vec<(Action, Rect)>,
    draft: Option<Draft>,
    adding: Option<String>,
    template: String,
    editor: Option<PromptEditor>,
    instruction: Option<String>,
    notes: Option<SelectedNotes>,
    status: String,
    scroll: u16,
}

struct PromptEditor {
    text: String,
    cursor: usize,
    follow_cursor: bool,
}

enum SelectedNotes {
    Loading(String),
    Ready,
    Failed(String),
}

impl PromptEditor {
    fn insert(&mut self, text: &str) {
        let room = TEMPLATE_MAX.saturating_sub(self.text.chars().count());
        let text: String = text
            .chars()
            .filter(|&ch| ch == '\n' || !ch.is_control())
            .take(room)
            .collect();
        self.text
            .insert_str(super::input::byte_at(&self.text, self.cursor), &text);
        self.cursor += text.chars().count();
        self.follow_cursor = true;
    }

    fn delete(&mut self) {
        let start = super::input::byte_at(&self.text, self.cursor);
        let end = super::input::byte_at(&self.text, self.cursor + 1);
        self.text.replace_range(start..end, "");
    }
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
    EditPrompt,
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

    fn pair(&self) -> Option<[RuminationTerm; 2]> {
        Some([
            self.terms.get(self.slots[0]?)?.clone(),
            self.terms.get(self.slots[1]?)?.clone(),
        ])
    }

    fn reset_preview(&mut self) {
        self.instruction = None;
        self.notes = None;
        self.scroll = 0;
    }

    fn needs_notes(&self) -> bool {
        self.slots[1].is_some()
            && self
                .slots
                .iter()
                .flatten()
                .any(|&i| self.terms[i].kind == RuminationKind::Note)
            && !matches!(self.notes, Some(SelectedNotes::Ready))
    }

    pub(super) fn apply_notes(&mut self, id: &str, result: Result<[Option<String>; 2], String>) {
        if !matches!(&self.notes, Some(SelectedNotes::Loading(request)) if request == id) {
            return;
        }
        self.notes = Some(match result {
            Ok(excerpts) => {
                for (index, excerpt) in self.slots.into_iter().zip(excerpts) {
                    if let (Some(i), Some(excerpt)) = (index, excerpt) {
                        self.terms[i].excerpt = excerpt;
                    }
                }
                SelectedNotes::Ready
            }
            Err(error) => SelectedNotes::Failed(error),
        });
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
        self.reset_preview();
        self.status.clear();
        if let Some(mut pair) = self.pair() {
            if let Err(error) = ruminations::prepare_pair(&mut pair) {
                self.slots[1] = None;
                self.status = error;
            }
        }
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
    if ui.rumination.draft.is_none()
        && ui.rumination.adding.is_none()
        && ui.rumination.slots[0].is_none()
    {
        if ui.rumination.cloud.name.is_empty() {
            ui.rumination.cloud.name = ACTIVE_CLOUD.into();
        }
        match data.map(|data| ruminations::open(data, ACTIVE_CLOUD)) {
            Some(Ok(cloud)) => {
                ui.rumination.template.clone_from(&cloud.prompt_template);
                ui.rumination.cloud = cloud;
            }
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
    }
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
    seed.insert(
        0,
        RuminationTerm {
            kind: RuminationKind::Reflection,
            label: REFLECTION.into(),
            source: "常驻词".into(),
            excerpt: String::new(),
        },
    );
    ui.rumination.seed = seed;
    ui.rumination.rebuild();
}

pub(super) fn reply(ui: &mut UiState, id: &str, result: Result<RuminationLink, String>) {
    ui.rumination.reply(id, result);
}

pub(super) fn request_notes(
    state: &mut State,
    remote: bool,
    tx: &mpsc::UnboundedSender<super::Note>,
) {
    if !state.open || state.notes.is_some() || !state.needs_notes() {
        return;
    }
    let Some(pair) = state.pair() else { return };
    let id = rumi_core::protocol::nid();
    state.notes = Some(SelectedNotes::Loading(id.clone()));
    let tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = (|| {
            let mut excerpts = [None, None];
            for (i, term) in pair.into_iter().enumerate() {
                if term.kind == RuminationKind::Note {
                    let content = crate::agent::tools::note::read_note_for_ui(remote, &term.source)
                        .map_err(|error| format!("读取「{}」失败：{error}", term.label))?;
                    let (_, body) = crate::agent::rule_notes::split_frontmatter(&content);
                    excerpts[i] = Some(ruminations::excerpt(body));
                }
            }
            Ok(excerpts)
        })();
        let _ = tx.send(super::Note::RuminationNotes(id, result));
    });
}

pub(super) fn paste(state: &mut State, text: &str) {
    if let Some(editor) = &mut state.editor {
        editor.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
    } else if let Some(input) = &mut state.adding {
        let room = LABEL_MAX - input.chars().count();
        input.extend(text.chars().filter(|ch| !ch.is_control()).take(room));
    }
}

pub(super) fn key(state: &mut State, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) {
    if state.editor.is_some() {
        edit_key(state, key);
        return;
    }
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
        KeyCode::Char('e') if key.modifiers.is_empty() => action(state, Action::EditPrompt, net),
        KeyCode::Char('r') if key.modifiers.is_empty() => action(state, Action::Reflect, net),
        KeyCode::Backspace => action(state, Action::Undo, net),
        KeyCode::Delete if key.kind == KeyEventKind::Press => action(state, Action::Remove, net),
        KeyCode::Up | KeyCode::Char('k')
            if state.slots[1].is_some() || state.preview().is_some() =>
        {
            state.scroll = state.scroll.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j')
            if state.slots[1].is_some() || state.preview().is_some() =>
        {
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

fn edit_key(state: &mut State, key: KeyEvent) {
    let pair = if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
        state.pair()
    } else {
        None
    };
    let Some(editor) = &mut state.editor else {
        return;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    editor.follow_cursor = !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown);
    match key.code {
        KeyCode::Esc => {
            state.editor = None;
            state.status.clear();
            state.scroll = 0;
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => editor.insert("\n"),
        KeyCode::Enter if key.kind == KeyEventKind::Press => {
            let text = editor.text.trim();
            let result = if text.is_empty() {
                Ok(None)
            } else {
                preview_instruction(pair, text).map(Some)
            };
            match result {
                Ok(instruction) => {
                    state.template = text.to_owned();
                    state.instruction = instruction;
                    state.editor = None;
                    state.scroll = 0;
                    state.status.clear();
                }
                Err(error) => state.status = error,
            }
        }
        KeyCode::Char('s') if ctrl => save_template(state, crate::data_dir()),
        KeyCode::Char('u') if ctrl => {
            editor.text.clear();
            editor.cursor = 0;
            state.scroll = 0;
        }
        KeyCode::Left => editor.cursor = editor.cursor.saturating_sub(1),
        KeyCode::Right => editor.cursor = (editor.cursor + 1).min(editor.text.chars().count()),
        KeyCode::Home => editor.cursor = 0,
        KeyCode::End => editor.cursor = editor.text.chars().count(),
        KeyCode::PageUp => state.scroll = state.scroll.saturating_sub(5),
        KeyCode::PageDown => state.scroll = state.scroll.saturating_add(5),
        KeyCode::Backspace if editor.cursor > 0 => {
            editor.cursor -= 1;
            editor.delete();
        }
        KeyCode::Delete => editor.delete(),
        KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            let mut bytes = [0; 4];
            editor.insert(ch.encode_utf8(&mut bytes));
        }
        _ => {}
    }
}

fn save_template(state: &mut State, data: Option<&std::path::Path>) {
    let Some(editor) = &state.editor else {
        return;
    };
    let result = data
        .ok_or_else(|| "找不到本机数据目录".into())
        .and_then(|data| ruminations::save_template(data, &state.cloud.name, &editor.text));
    match result {
        Ok(cloud) => {
            // Only sync the template here; rebuilding could move the selected material.
            state.template.clone_from(&cloud.prompt_template);
            state.cloud.prompt_template = cloud.prompt_template;
            state.instruction = None;
            state.status = if state.template.is_empty() {
                "已清空默认模板".into()
            } else {
                "已保存为此云的默认模板".into()
            };
        }
        Err(error) => state.status = error,
    }
}

fn preview_instruction(
    pair: Option<[RuminationTerm; 2]>,
    template: &str,
) -> Result<String, String> {
    let mut pair = pair.ok_or("请先选两个词")?;
    ruminations::prepare_pair(&mut pair)?;
    ruminations::render_instruction(template, &pair)
}

fn action(state: &mut State, act: Action, net: Option<&mpsc::Sender<ClientMsg>>) {
    if act == Action::Close {
        if state.editor.take().is_some() {
            state.scroll = 0;
            state.status.clear();
        } else if state.adding.take().is_none() {
            state.open = false;
        }
        return;
    }
    if state.pending() || state.adding.is_some() || state.editor.is_some() {
        return;
    }
    if state.needs_notes() && matches!(act, Action::Primary | Action::EditPrompt) {
        if matches!(state.notes, Some(SelectedNotes::Failed(_))) {
            state.notes = None;
            state.status.clear();
        }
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
                state.reset_preview();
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
        Action::EditPrompt if state.slots[1].is_some() && state.draft.is_none() => {
            state.editor = Some(PromptEditor {
                text: state.template.clone(),
                cursor: state.template.chars().count(),
                follow_cursor: true,
            });
            state.scroll = 0;
            state.status.clear();
        }
        Action::EditPrompt => {}
        Action::Undo => {
            state.draft = None;
            state.reset_preview();
            if state.slots[1].take().is_none() {
                state.slots[0] = None;
            }
            state.status.clear();
        }
        Action::Primary if state.preview().is_some() => save(state, crate::data_dir()),
        Action::Primary if state.instruction.is_some() => collide(state, net),
        Action::Primary if state.slots[1].is_some() => {
            if state.template.trim().is_empty() {
                action(state, Action::EditPrompt, net);
            } else {
                match preview_instruction(state.pair(), &state.template) {
                    Ok(instruction) => {
                        state.instruction = Some(instruction);
                        state.scroll = 0;
                        state.status.clear();
                    }
                    Err(error) => state.status = error,
                }
            }
        }
        Action::Primary if state.terms.is_empty() => state.adding = Some(String::new()),
        Action::Primary => {
            if state.slots == [Some(state.focused), None] {
                state.status = "请选择另一个词；退格可撤回 A".into();
                return;
            }
            state.select();
            if state.status.is_empty() && state.slots[1].is_none() && state.slots[0].is_some() {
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
            state.reset_preview();
            state.focused = index.min(state.terms.len().saturating_sub(1));
            state.actions.clear();
        }
        Err(error) => state.status = error,
    }
}

fn collide(state: &mut State, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(pair) = state.pair() else {
        state.status = "请先选两个词".into();
        return;
    };
    let Some(net) = net else {
        state.status = "尚未连上 Hub".into();
        return;
    };
    let id = format!("{}-{}", std::process::id(), rumi_core::protocol::nid());
    if net
        .try_send(ClientMsg::Ruminate {
            id: id.clone(),
            prompt_template: state.template.clone(),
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
            state.reset_preview();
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
                if *act == Action::Primary && (state.adding.is_some() || state.editor.is_some()) {
                    key(
                        state,
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        net,
                    );
                } else {
                    action(state, *act, net);
                }
            } else if state.draft.is_none() && state.adding.is_none() && state.editor.is_none() {
                if let Some((id, _)) = state.hits.iter().find(|(_, rect)| rect.contains(point)) {
                    state.focused = *id;
                    if state.slots[1].is_some() {
                        state.slots[1] = None;
                        state.reset_preview();
                    }
                    action(state, Action::Primary, net);
                }
            }
        }
        MouseEventKind::ScrollUp if state.slots[1].is_some() || state.preview().is_some() => {
            state.scroll = state.scroll.saturating_sub(3)
        }
        MouseEventKind::ScrollDown if state.slots[1].is_some() || state.preview().is_some() => {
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

fn inset(area: Rect, x: u16, y: u16) -> Rect {
    area.inner(ratatui::layout::Margin::new(x, y))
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
        .border_style(Style::default().fg(palette.rule));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    if inside.height < 6 || inside.width < 5 {
        frame.render_widget(Paragraph::new("放大窗口 · Esc 返回"), inside);
        return;
    }
    let inner = inset(
        inside,
        if inside.width >= 9 { PADDING } else { 0 },
        if inside.height >= 11 { PADDING } else { 0 },
    );
    let goal_height = if inner.height >= 12 { 2 } else { 1 };
    let goal = Rect::new(inner.x, inner.y, inner.width, goal_height);
    let heading = Line::styled(
        format!("◈ 思考云 / {}", state.cloud.name),
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_widget(
        Paragraph::new(vec![
            heading,
            Line::styled(
                if state.topics.is_empty() {
                    "选两项开始".to_owned()
                } else {
                    format!("近期线索  {}", state.topics)
                },
                Style::default().fg(palette.summary),
            ),
        ]),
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
    if (state.slots[1].is_some() && !state.pending()) || state.preview().is_some() {
        draw_details(frame, state, stage, palette);
    } else if stage.width >= 78 {
        let side = (stage.width / 3).clamp(28, 42);
        let map = Rect::new(stage.x, stage.y, stage.width - side - PADDING, stage.height);
        draw_map(frame, state, map, palette);
        let right = Rect::new(map.right() + PADDING, stage.y, side, stage.height);
        draw_details(frame, state, right, palette);
    } else if state.adding.is_some() {
        draw_details(frame, state, stage, palette);
    } else {
        draw_map(frame, state, stage, palette);
    }
    draw_dock(frame, state, dock, palette);
}

fn draw_map(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    if area.is_empty() {
        return;
    }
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
    if let Some(editor) = &state.editor {
        let heading = "提示词  {{词A}} {{词B}} {{描述A}} {{描述B}}";
        draw_line(
            frame,
            Rect::new(body.x, body.y, body.width, 1),
            heading.into(),
            palette.accent,
        );
        let editor_body = Rect::new(body.x, body.y + 1, body.width, body.height - 1);
        draw_editor(frame, editor_body, editor, &mut state.scroll, palette);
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
        if body.height >= 4 {
            lines.push(Line::styled(
                "新联结 · 模型联想，未核实",
                Style::default().fg(palette.dim),
            ));
            lines.push(Line::default());
        }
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
    } else if let Some(pair) = state.pair() {
        draw_pair(frame, state, body, palette, pair);
        return;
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
            lines.push(Line::raw(term.excerpt.clone()));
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

fn draw_pair(
    frame: &mut Frame,
    state: &mut State,
    body: Rect,
    palette: Palette,
    pair: [RuminationTerm; 2],
) {
    let preview = state.instruction.as_deref().filter(|_| !state.pending());
    let pair_height = if preview.is_some() && body.height >= 3 {
        (body.height / 2).max(1)
    } else if preview.is_some() {
        0
    } else {
        body.height
    };
    let gap = PADDING.min(body.width);
    let left = (body.width - gap) / 2;
    for (term, x, width, label, color) in [
        (&pair[0], body.x, left, "A", palette.accent),
        (
            &pair[1],
            body.x + left + gap,
            body.width - left - gap,
            "B",
            palette.peer,
        ),
    ] {
        if width == 0 || pair_height == 0 {
            continue;
        }
        draw_line(
            frame,
            Rect::new(x, body.y, width, 1),
            format!("{label}  {}", term.label),
            color,
        );
        if pair_height > 1 {
            let material = format!("{}\n{}", term.source, term.excerpt);
            let mut scroll = if preview.is_none() { state.scroll } else { 0 };
            draw_scrollable(
                frame,
                Rect::new(x, body.y + 1, width, pair_height - 1),
                &material,
                &mut scroll,
                palette.body,
            );
        }
    }
    if let Some(instruction) = preview {
        let height = body.height - pair_height;
        let y = body.y + pair_height;
        if height > 1 {
            draw_line(
                frame,
                Rect::new(body.x, y, body.width, 1),
                "提示词预览".into(),
                palette.accent,
            );
        }
        let heading = u16::from(height > 1);
        draw_scrollable(
            frame,
            Rect::new(body.x, y + heading, body.width, height - heading),
            instruction,
            &mut state.scroll,
            palette.body,
        );
    }
}

fn draw_scrollable(frame: &mut Frame, area: Rect, text: &str, scroll: &mut u16, color: Color) {
    if area.is_empty() {
        return;
    }
    let lines: Vec<_> = text
        .split('\n')
        .flat_map(|line| {
            super::paint::wrap_spans(vec![Span::raw(line.to_owned())], usize::from(area.width))
                .into_iter()
                .map(Line::from)
        })
        .collect();
    draw_lines(frame, area, lines, scroll, color);
}

fn draw_editor(
    frame: &mut Frame,
    area: Rect,
    editor: &PromptEditor,
    scroll: &mut u16,
    palette: Palette,
) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    let mut cursor = super::input::byte_at(&editor.text, editor.cursor);
    let cursor_style = Style::default().fg(palette.accent);
    let mut lines = Vec::new();
    let mut cursor_row = None;
    for text in editor.text.split('\n') {
        let spans = if cursor_row.is_none() && cursor <= text.len() {
            let (before, after) = text.split_at(cursor);
            vec![
                Span::raw(before.to_owned()),
                Span::styled("▏", cursor_style),
                Span::raw(after.to_owned()),
            ]
        } else {
            cursor = cursor.saturating_sub(text.len() + 1);
            vec![Span::raw(text.to_owned())]
        };
        for row in super::paint::wrap_spans(spans, width) {
            if row.iter().any(|span| span.style == cursor_style) {
                cursor_row = Some(lines.len() as u16);
            }
            lines.push(Line::from(row));
        }
    }
    if let Some(row) = cursor_row.filter(|_| editor.follow_cursor) {
        *scroll = (*scroll).clamp((row + 1).saturating_sub(area.height), row);
    }
    draw_lines(frame, area, lines, scroll, palette.body);
}

fn draw_lines(frame: &mut Frame, area: Rect, lines: Vec<Line<'_>>, scroll: &mut u16, color: Color) {
    *scroll = (*scroll).min(lines.len().saturating_sub(usize::from(area.height)) as u16);
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(color))
            .scroll((*scroll, 0)),
        area,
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
    } else if state.editor.is_some() {
        "Shift+Enter 换行 · Ctrl+S 存默认 · Esc 取消"
    } else if state.pending() {
        "正在碰撞，退出抽屉也会继续"
    } else if state.preview().is_some() {
        "↑↓ 滚动预览 · 退格换词"
    } else if let Some(SelectedNotes::Failed(error)) = &state.notes {
        error
    } else if state.needs_notes() {
        "正在读取所选笔记摘要"
    } else if state.instruction.is_some() {
        "↑↓ 滚动提示词 · e 编辑 · 退格换词"
    } else if state.slots[1].is_some() {
        if state.template.trim().is_empty() {
            "提示词为空，尚未运行"
        } else {
            "已载入模板，预览后可运行"
        }
    } else if state.terms.is_empty() {
        "添加两个词，碰撞出一条新联结"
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
    } else if state.editor.is_some() {
        "预览"
    } else if state.preview().is_some() {
        "保存笔记"
    } else if state.pending() {
        "碰撞中…"
    } else if matches!(state.notes, Some(SelectedNotes::Failed(_))) {
        "重试读取"
    } else if state.needs_notes() {
        "读取笔记…"
    } else if state.terms.is_empty() {
        "添加第一个词"
    } else if state.instruction.is_some() {
        "运行"
    } else if state.slots[1].is_some() {
        if state.template.trim().is_empty() {
            "编辑提示词"
        } else {
            "预览提示词"
        }
    } else if state.slots[0].is_some() {
        "选作 B"
    } else {
        "选作 A"
    };
    let primary_text = format!(" Enter  {primary} ");
    let padding = " ".repeat(if area.width >= 40 {
        usize::from(PADDING)
    } else {
        0
    });
    let mut x = area.x;
    for (act, label) in [
        (Action::Primary, primary_text.as_str()),
        (Action::EditPrompt, " e 编辑 "),
        (Action::Reflect, " r 反思 "),
        (Action::Add, " + 加词 "),
        (Action::Remove, " Del 移除 "),
        (Action::Undo, " ↶ 撤回 "),
        (Action::Close, " Esc 返回 "),
    ] {
        if state.editor.is_some() && !matches!(act, Action::Primary | Action::Close) {
            continue;
        }
        if act == Action::EditPrompt
            && (state.slots[1].is_none()
                || state.draft.is_some()
                || state.adding.is_some()
                || state.needs_notes())
        {
            continue;
        }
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
        let label = format!("{padding}{label}{padding}");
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
        x += width + PADDING + 1;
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
        assert!(rx.try_recv().is_err());
        let [reflection, executor] = state.pair().unwrap();
        assert_eq!(reflection.kind, RuminationKind::Reflection);
        assert!(reflection.excerpt.is_empty());
        assert_eq!(executor.kind, RuminationKind::Executor);
        assert_eq!(executor.source, "runner");
    }

    #[test]
    fn resize_keeps_focus_slots_and_non_overlapping_labels() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut state = fixture();
        state.select();
        state.focused = 1;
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
        state.select();
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        assert!(state.hits.is_empty());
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
    fn keyboard_and_mouse_pick_two_words_then_preview_before_running() {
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
                assert!(rx.try_recv().is_err());
            }
            assert_eq!(state.slots, [Some(0), Some(1)]);
            assert!(state.template.is_empty());
            key(&mut state, enter, Some(&tx));
            assert!(state.editor.is_some());
            key(&mut state, enter, Some(&tx));
            assert!(state.instruction.is_none());
            assert!(rx.try_recv().is_err());
            key(&mut state, enter, Some(&tx));
            paste(&mut state, "比较{{词A}}和{{词B}}");
            key(&mut state, enter, Some(&tx));
            assert_eq!(
                state.instruction.as_deref(),
                Some("比较词条甲和long mixed 中英 term")
            );
            assert!(rx.try_recv().is_err());
            key(&mut state, enter, Some(&tx));
            assert!(
                matches!(rx.try_recv(), Ok(ClientMsg::Ruminate { prompt_template, pair, .. })
                if prompt_template == "比较{{词A}}和{{词B}}"
                    && pair[0].label == state.terms[0].label && pair[1].label == state.terms[1].label)
            );
            key(&mut state, enter, Some(&tx));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn saved_template_waits_for_selected_note_snapshot_and_manual_confirmation() {
        let mut state = fixture();
        state.template = "分析 {{描述B}}".into();
        state.terms[1].kind = RuminationKind::Note;
        state.terms[1].excerpt = "缓存旧摘要".into();
        state.slots = [Some(0), Some(1)];
        state.notes = Some(SelectedNotes::Loading("active".into()));
        let (tx, mut rx) = mpsc::channel(2);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        state.apply_notes("stale", Ok([None, Some("未选中的笔记".into())]));
        key(&mut state, enter, Some(&tx));
        assert!(state.instruction.is_none());
        assert!(rx.try_recv().is_err());

        state.apply_notes("active", Ok([None, Some("与预览一致的摘要".into())]));
        key(&mut state, enter, Some(&tx));
        assert_eq!(state.instruction.as_deref(), Some("分析 与预览一致的摘要"));
        assert!(rx.try_recv().is_err());
        key(&mut state, enter, Some(&tx));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Ruminate { pair, .. })
            if pair[1].excerpt == "与预览一致的摘要"));
    }

    #[test]
    fn cloud_and_pair_panels_keep_text_off_the_border() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut state = fixture();
        state.cloud.name = "当前活跃".into();
        state.slots = [Some(0), Some(1)];
        state.terms[0].excerpt = "甲的描述".into();
        state.terms[1].excerpt = "乙的描述".into();
        let mut terminal = Terminal::new(TestBackend::new(108, 27)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state, palette()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| -> String { (3..105).map(|x| buffer[(x, y)].symbol()).collect() };
        assert!(row(2).chars().all(|ch| "╭─╮".contains(ch)));
        assert!(row(3).chars().all(|ch| "│ ".contains(ch)));
        assert!(row(4).chars().all(|ch| "│ ".contains(ch)));
        assert!(row(5).starts_with("│  ◈ 思 考 云 "));
        assert!(row(7).contains("╭"));
        assert!(row(9).chars().all(|ch| "│ ".contains(ch)));
        assert!(row(10).contains("A  词 条 甲 "));
        assert!(row(10).contains("B  long mixed"));
        assert!(row(12).contains("甲 的 描 述 "));
        assert!(row(12).contains("乙 的 描 述 "));
    }

    #[test]
    fn starfield_has_braille_outside_label_rectangles_and_preview_fits_narrow_terminal() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut state = fixture();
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
