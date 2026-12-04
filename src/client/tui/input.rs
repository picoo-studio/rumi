//! input responsibility extracted from the event loop.

use super::*;
use std::path::{Path, PathBuf};

const INPUT_HISTORY_LIMIT: usize = 200;

#[derive(Default)]
pub(super) struct InputHist {
    pub(super) items: Vec<String>,
    pub(super) pos: Option<usize>,
    pub(super) one_shot: OneShotKeys,
}

#[derive(Default)]
pub(super) struct OneShotKeys {
    pub(super) track_releases: bool,
    held: HashSet<KeyCode>,
}

fn input_history_path(data: &Path) -> PathBuf {
    data.join("input-history.json")
}

pub(super) fn load_persisted_history(data: &Path) -> Vec<String> {
    let path = input_history_path(data);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(mut items) = serde_json::from_str::<Vec<String>>(&raw) else {
        return Vec::new();
    };
    items.retain(|item| !item.trim().is_empty());
    if items.len() > INPUT_HISTORY_LIMIT {
        items.drain(..items.len() - INPUT_HISTORY_LIMIT);
    }
    items
}

pub(super) fn save_persisted_history(data: &Path, items: &[String]) {
    let path = input_history_path(data);
    let mut values: Vec<String> = items
        .iter()
        .filter_map(|item| {
            let text = item.trim();
            (!text.is_empty()).then(|| text.to_string())
        })
        .collect();
    if values.len() > INPUT_HISTORY_LIMIT {
        values.drain(..values.len() - INPUT_HISTORY_LIMIT);
    }
    if let Err(error) = std::fs::create_dir_all(data) {
        crate::log_err(data, &format!("输入历史目录创建失败: {error}"));
        return;
    }
    let encoded = match serde_json::to_vec(&values) {
        Ok(encoded) => encoded,
        Err(error) => {
            crate::log_err(data, &format!("输入历史编码失败: {error}"));
            return;
        }
    };
    if let Err(error) = std::fs::write(&path, encoded) {
        crate::log_err(data, &format!("输入历史写入失败: {error}"));
    }
}

impl OneShotKeys {
    fn press(&mut self, key: KeyEvent) -> bool {
        key.kind == KeyEventKind::Press && (!self.track_releases || self.held.insert(key.code))
    }

    fn release(&mut self, key: KeyEvent) {
        self.held.remove(&key.code);
    }
}

pub(super) fn is_paste_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(key.code, KeyCode::Char('v' | 'V'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
}

pub(super) fn input_note(
    ev: Event,
    read_clipboard: impl FnOnce() -> Result<clipboard::Content, String>,
) -> Note {
    let clipboard_paste = match &ev {
        Event::Key(key) => is_paste_key(key),
        Event::Paste(text) => text.is_empty(),
        _ => false,
    };
    if clipboard_paste {
        Note::Clipboard(read_clipboard())
    } else {
        Note::Key(ev)
    }
}

pub(super) fn reset_hint(ui: &mut UiState) {
    ui.toast.clear();
}

pub(super) fn paste_text(ui: &mut UiState, text: &str) {
    reset_hint(ui);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let at = byte_at(&ui.input, ui.cursor);
    let count = text.chars().count();
    let pasted = attachments::tags(&text);
    let leading = attachments::starts_with_image_path(&text)
        && attachments::tags(&ui.input[..at])
            .last()
            .is_some_and(|tag| {
                tag.range.end == ui.cursor
                    && attachments::starts_with_image_path(
                        &ui.input[byte_at(&ui.input, tag.range.start)..at],
                    )
            });
    let trailing = pasted.last().is_some_and(|tag| {
        tag.range.end == count
            && attachments::starts_with_image_path(&text[byte_at(&text, tag.range.start)..])
    }) && attachments::starts_with_image_path(&ui.input[at..]);
    let mut inserted = String::new();
    if leading {
        inserted.push(' ');
    }
    inserted.push_str(&text);
    if trailing {
        inserted.push(' ');
    }
    ui.input.insert_str(at, &inserted);
    ui.cursor += usize::from(leading) + count;
    ui.cursor = attachments::snap_cursor(&ui.input, ui.cursor);
    ui.comp_key.clear();
}

pub(super) fn apply_paste(ui: &mut UiState, content: Result<clipboard::Content, String>) {
    if term_links::confirmation_pending(ui) {
        ui.toast = "请先按 Enter 确认或 Esc 取消".into();
        return;
    }
    if super::progress::open(ui) {
        ui.toast = match content {
            Err(error) => error,
            Ok(_) => "进展抽屉只读；Esc 返回输入".into(),
        };
        return;
    }
    if ui.tasks.page == tasks::Page::Tasks {
        if tasks::task_focused(ui) {
            match content {
                Ok(clipboard::Content::Text(text)) => {
                    if !tasks::merge_paste(ui, &text) {
                        tasks::answer_paste(ui, &text);
                    }
                }
                Ok(clipboard::Content::Image(_)) => ui.toast = "确认回答只接受文本".into(),
                Err(error) => ui.toast = error,
            }
        }
        return;
    }
    if term_links::drawer_open(ui) {
        ui.toast = match content {
            Err(error) => error,
            Ok(_) => "待决抽屉只读；Esc 返回输入".into(),
        };
        return;
    }
    match content {
        Ok(clipboard::Content::Text(text)) => paste_text(ui, &text),
        Ok(clipboard::Content::Image(image)) => {
            ui.images.push(image);
            if let Err(e) = validate_images(&ui.images) {
                ui.images.pop();
                ui.toast = e;
            } else {
                ui.toast = format!("已粘贴图片，共 {} 张，Enter 发送", ui.images.len());
            }
        }
        Err(e) => ui.toast = e,
    }
}

pub(super) fn submit_images(
    ui: &mut UiState,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    let Some(tx) = net_tx.filter(|_| !ui.name.is_empty()) else {
        ui.toast = "还没连上，图片未发送".into();
        return false;
    };
    let raw = ui.input.trim();
    if raw.starts_with('/') && !attachments::starts_with_image(raw) {
        ui.toast = "图片不能随斜杠命令发送；清空文字后按 Backspace 可移除图片".into();
        return false;
    }
    let mut text = if raw.is_empty() {
        "请识别图片内容".to_string()
    } else {
        raw.to_string()
    };
    if find_mention(ui, &text).is_some_and(|hit| mention_body(&text, hit.start, hit.end).is_empty())
    {
        text.push_str(" 请识别图片内容");
    }
    let (to, runner) = match agent_route(ui, &text) {
        Some(AgentRoute::Bad(e)) => {
            ui.toast = e;
            return false;
        }
        Some(AgentRoute::Mine) => (None, None),
        Some(AgentRoute::Peer(peer)) => (None, Some(peer)),
        Some(AgentRoute::Rumi) => (None, Some(RUMI.into())),
        None => match &ui.view {
            View::Room => (None, Some(RUMI.into())),
            View::Dm(peer) => (Some(peer.clone()), None),
        },
    };
    let room = to.is_none();
    let id = super::activity::message_id();
    let msg = ClientMsg::Ask {
        text: text.clone(),
        to,
        runner,
        images: ui.images.clone(),
        id: id.clone(),
    };
    if let Err(e) = rumi_core::wire::frame_of(&msg) {
        ui.toast = format!("图片消息无法发送: {e}");
        return false;
    }
    if let Err(e) = tx.try_send(msg) {
        ui.toast = format!("图片消息未发送: {e}");
        return false;
    }
    history.push(text.clone());
    *hist_pos = None;
    super::activity::sending(ui, &text, room, &id);
    ui.pending_send.push_back(PendingSend { id, text });
    ui.input.clear();
    ui.images.clear();
    ui.cursor = 0;
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = "图片消息已发送".into();
    false
}

pub(super) fn handle_key(
    ui: &mut UiState,
    ev: Event,
    hist: &mut InputHist,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Release => {
            hist.one_shot.release(key);
            false
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key
                    .modifiers
                    .intersects(KeyModifiers::SUPER | KeyModifiers::SHIFT)
                && key.code == KeyCode::Char('c')
            {
                match super::commands::request_stop(
                    ui,
                    net_tx,
                    inflight,
                    None,
                    super::commands::StopSource::CtrlC,
                ) {
                    super::commands::StopResult::Stopped | super::commands::StopResult::Failed => {
                        return false;
                    }
                    super::commands::StopResult::NoTarget => {}
                }
                return true;
            }
            if is_copy_key(&key) && copy_selection(ui) {
                return false;
            }
            room_key_tracked(
                ui,
                key,
                &mut hist.items,
                &mut hist.pos,
                net_tx,
                inflight,
                &mut hist.one_shot,
            )
        }
        Event::Mouse(_) if term_links::confirmation_pending(ui) => false,
        Event::Mouse(mouse) if super::progress::open(ui) => {
            if matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                let code = if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                super::progress::key(ui, KeyEvent::new(code, KeyModifiers::NONE));
            }
            false
        }
        Event::Mouse(mouse) if term_links::drawer_open(ui) => {
            match mouse.kind {
                MouseEventKind::Up(MouseButton::Left) => {
                    term_links::click(ui, net_tx, mouse.column, mouse.row);
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let code = if mouse.kind == MouseEventKind::ScrollUp {
                        KeyCode::Up
                    } else {
                        KeyCode::Down
                    };
                    term_links::key(ui, KeyEvent::new(code, KeyModifiers::NONE), net_tx);
                }
                _ => {}
            }
            false
        }
        Event::Mouse(mouse) => {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left)
                    if frame::in_transcript(ui, mouse.column, mouse.row) =>
                {
                    ui.selection_anchor = Some((mouse.column, mouse.row));
                    ui.selection_end = Some((mouse.column, mouse.row));
                }
                MouseEventKind::Drag(MouseButton::Left) if ui.selection_anchor.is_some() => {
                    ui.selection_end = Some((mouse.column, mouse.row));
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let moved = ui.selection_anchor != ui.selection_end;
                    if !moved {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                    } else if frame::in_transcript(ui, mouse.column, mouse.row)
                        && frame::in_transcript(
                            ui,
                            ui.selection_anchor.unwrap().0,
                            ui.selection_anchor.unwrap().1,
                        )
                    {
                        copy_selection(ui);
                    } else {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                    }
                    if !moved
                        && (tasks::click_modified(
                            ui,
                            net_tx,
                            mouse.column,
                            mouse.row,
                            mouse.modifiers,
                        ) || super::progress::click(ui, mouse.column, mouse.row)
                            || term_links::click(ui, net_tx, mouse.column, mouse.row))
                    {
                        return false;
                    }
                    if !moved
                        && frame::in_transcript(ui, mouse.column, mouse.row)
                        && !hand_error(ui, net_tx, mouse.column, mouse.row)
                        && !click_notice(ui, mouse.column, mouse.row)
                        && !click_reply(ui, mouse.column, mouse.row)
                    {
                        click_name(ui, mouse.column, mouse.row);
                    }
                }
                _ => {
                    if !tasks::wheel(ui, net_tx, mouse.column, mouse.row, mouse.kind) {
                        wheel(ui, mouse.kind);
                    }
                }
            }
            false
        }
        Event::Resize(_, _) => false,
        Event::Paste(text)
            if term_links::confirmation_pending(ui)
                || term_links::drawer_open(ui)
                || super::progress::open(ui) =>
        {
            apply_paste(ui, Ok(clipboard::Content::Text(text)));
            false
        }
        Event::Paste(text) if ui.tasks.page == tasks::Page::Tasks => {
            if !tasks::merge_paste(ui, &text) {
                tasks::answer_paste(ui, &text);
            }
            false
        }
        Event::Paste(text) => {
            paste_text(ui, &text);
            hist.pos = None;
            false
        }
        _ => false,
    }
}

pub(super) fn is_copy_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(key.code, KeyCode::Char('c' | 'C'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
}

pub(super) fn copy_selection(ui: &mut UiState) -> bool {
    let Some((start, end)) = ui.selection_anchor.zip(ui.selection_end) else {
        return false;
    };
    let Some(text) = frame::selected_text(ui, start, end).filter(|text| !text.is_empty()) else {
        return false;
    };
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => ui.toast = "已复制选中文案".into(),
        Err(e) => ui.toast = format!("复制失败: {e}"),
    }
    true
}

fn room_key_tracked(
    ui: &mut UiState,
    key: KeyEvent,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
    one_shot: &mut OneShotKeys,
) -> bool {
    let refresh_task_pages = |ui: &mut UiState| {
        if let Some(net) = net_tx {
            if net.try_send(ClientMsg::Tasks).is_err() {
                ui.toast = "任务页数据请求没发出去".into();
            }
            let _ = net.try_send(ClientMsg::Crons);
            let _ = net.try_send(ClientMsg::DeletedTasks);
        } else {
            ui.toast = "还没连上 hub，任务与定时取不到（笔记读本地盘）".into();
        }
    };
    if ui.tasks.page == tasks::Page::Tasks && tasks::reassign_key(ui, key, net_tx) {
        return false;
    }
    if ui.tasks.page == tasks::Page::Tasks && tasks::merge_key(ui, key, net_tx) {
        return false;
    }
    if term_links::confirmation_key(ui, key, net_tx) {
        return false;
    }
    if super::progress::key(ui, key) {
        return false;
    }
    if term_links::key(ui, key, net_tx) {
        return false;
    }
    if tasks::withdraw_key(ui, key, net_tx) {
        return false;
    }

    reset_hint(ui);
    if ui.tasks.page != tasks::Page::Tasks && notice_key_event(ui, &key) {
        return false;
    }
    if ui.tasks.page == tasks::Page::Tasks {
        if tasks::task_focused(ui)
            && matches!(key.code, KeyCode::Char('g' | 'G'))
            && key
                .modifiers
                .intersects(KeyModifiers::SUPER | KeyModifiers::CONTROL)
        {
            if key.kind == KeyEventKind::Press {
                tasks::begin_merge(ui);
            }
            return false;
        }
        if tasks::task_focused(ui) && tasks::answer_key_event(ui, key, net_tx) {
            return false;
        }
        if tasks::note_focused(ui) && tasks::notes_search_key(ui, key) {
            return false;
        }
        match key.code {
            KeyCode::BackTab => {
                tasks::toggle_back(ui);
                refresh_task_pages(ui);
                return false;
            }
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle(ui);
                refresh_task_pages(ui);
                return false;
            }
            KeyCode::Up => {
                tasks::move_selection(ui, -1);
                return false;
            }
            KeyCode::Down => {
                tasks::move_selection(ui, 1);
                return false;
            }
            KeyCode::Left if key.modifiers.is_empty() => {
                tasks::horizontal_pane_key(ui, false);
                return false;
            }
            KeyCode::Right if key.modifiers.is_empty() => {
                tasks::horizontal_pane_key(ui, true);
                return false;
            }
            KeyCode::Esc if tasks::task_focused(ui) && tasks::clear_marks(ui) => return false,
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Esc => {}
            KeyCode::Home | KeyCode::End if tasks::cron_focused(ui) => {
                cron::key(ui, key.code);
                return false;
            }
            _ if !tasks::task_focused(ui) => {
                if tasks::cron_focused(ui) {
                    match key.code {
                        KeyCode::Char(' ')
                            if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                        {
                            if one_shot.press(key) {
                                cron::toggle_key(ui, net_tx);
                            }
                        }
                        KeyCode::Enter => {
                            cron::key(ui, KeyCode::Enter);
                        }
                        KeyCode::Char('n' | 'N' | 'c' | 'C' | 'd' | 'D' | 'r' | 'R') => {
                            ui.toast = "请先选中任务".into();
                        }
                        _ => {}
                    }
                } else if tasks::note_focused(ui) {
                    match key.code {
                        KeyCode::Char('f' | 'F') => {
                            if one_shot.press(key) {
                                tasks::notes_filter_key(ui, key.code == KeyCode::Char('F'));
                            }
                        }
                        KeyCode::Char('g' | 'G') => {
                            if one_shot.press(key) {
                                tasks::notes_group_key(ui, key.code == KeyCode::Char('G'));
                            }
                        }
                        KeyCode::Char('n' | 'N' | 'c' | 'C' | 'd' | 'D' | 'r' | 'R')
                        | KeyCode::Char(' ') => {
                            ui.toast = "笔记只读".into();
                        }
                        _ => {}
                    }
                }
                return false;
            }
            KeyCode::Char('n' | 'N') => {
                tasks::begin_compose(ui, String::new());
                return false;
            }
            KeyCode::Char('c' | 'C') if key.modifiers.is_empty() => {
                tasks::continue_key(ui);
                return false;
            }
            KeyCode::Char('o' | 'O') if key.modifiers.is_empty() => {
                tasks::open_external_in_terminal_key(ui);
                return false;
            }
            KeyCode::Char(' ') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle_key(ui, net_tx);
                return false;
            }
            KeyCode::Char('d' | 'D') => {
                tasks::delete_key(ui, net_tx);
                return false;
            }
            KeyCode::Char('r' | 'R') if key.modifiers.is_empty() => {
                tasks::begin_reassign(ui);
                return false;
            }
            KeyCode::Char('e') if key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_goal(ui);
                }
                return false;
            }
            KeyCode::Char('t' | 'T') if key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_thinking(ui);
                }
                return false;
            }
            KeyCode::Char('v' | 'V') if key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_events(ui);
                }
                return false;
            }
            KeyCode::Enter if ui.input.trim().is_empty() && tasks::enter_key(ui) => {
                return false;
            }
            KeyCode::Char('g') if key.modifiers.is_empty() => {
                if !tasks::enter_key(ui) {
                    ui.toast = "这条不是定时任务".into();
                }
                return false;
            }
            _ => return false,
        }
    }
    match key.code {
        KeyCode::Tab | KeyCode::BackTab
            if !ui.name.is_empty()
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && hits(ui).is_empty() =>
        {
            tasks::toggle(ui);
            refresh_task_pages(ui);
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            paste_text(ui, "\n");
            *hist_pos = None;
        }
        KeyCode::Enter => {
            if !ui.images.is_empty() {
                return submit_images(ui, history, hist_pos, net_tx);
            }
            sync_comp(ui);
            if let Some(hit) = pending_completion(ui) {
                let submit_now = !hit.replace.ends_with(' ') && hits(ui).len() == 1;
                apply_hit(ui, &hit);
                if !submit_now {
                    return false;
                }
            }
            let pending = ui.input.trim();
            if !pending.is_empty()
                && (!pending.starts_with('/') || attachments::starts_with_image(pending))
                && net_tx.map_or(true, |tx| tx.is_closed())
            {
                ui.toast = "还没连上，消息留在输入框".into();
                return false;
            }
            let text = std::mem::take(&mut ui.input);
            ui.cursor = 0;
            *hist_pos = None;
            let text = text.trim().to_string();
            if text.is_empty() {
                return false;
            }
            history.push(text.clone());
            if handle_cmd(ui, &text, net_tx, inflight) {
                return true;
            }
        }
        KeyCode::Tab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            complete_input(ui);
        }
        KeyCode::Char(' ') | KeyCode::Null if key.modifiers.contains(KeyModifiers::CONTROL) => {
            complete_input(ui);
        }
        KeyCode::BackTab => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = if ui.comp_i == 0 { n - 1 } else { ui.comp_i - 1 };
            }
        }
        KeyCode::Backspace if ui.input.is_empty() && !ui.images.is_empty() => {
            ui.images.pop();
            ui.toast = if ui.images.is_empty() {
                "图片已移除".into()
            } else {
                format!("还剩 {} 张图片", ui.images.len())
            };
        }
        KeyCode::Backspace => attachments::erase(&mut ui.input, &mut ui.cursor, false),
        KeyCode::Delete => attachments::erase(&mut ui.input, &mut ui.cursor, true),
        KeyCode::Left => ui.cursor = attachments::step(&ui.input, ui.cursor, false),
        KeyCode::Right => ui.cursor = attachments::step(&ui.input, ui.cursor, true),
        KeyCode::Home => ui.cursor = 0,
        KeyCode::End => ui.cursor = ui.input.chars().count(),
        KeyCode::Up => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = if ui.comp_i == 0 { n - 1 } else { ui.comp_i - 1 };
            } else {
                recall(ui, history, hist_pos, true);
            }
        }
        KeyCode::Down => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = (ui.comp_i + 1) % n;
            } else {
                recall(ui, history, hist_pos, false);
            }
        }
        KeyCode::PageUp | KeyCode::PageDown if ui.tasks.page == tasks::Page::Tasks => {
            tasks::scroll_page(ui, key.code == KeyCode::PageUp);
        }
        KeyCode::PageUp => scroll_by(ui, ui.view_h.max(1) as usize, true),
        KeyCode::PageDown => scroll_by(ui, ui.view_h.max(1) as usize, false),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let bytes = byte_at(&ui.input, ui.cursor);
            ui.input.replace_range(..bytes, "");
            ui.cursor = 0;
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => delete_word(ui),
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let bytes = byte_at(&ui.input, ui.cursor);
            ui.input.truncate(bytes);
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => ui.cursor = 0,
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            ui.cursor = ui.input.chars().count()
        }
        KeyCode::Esc => {
            if matches!(
                super::commands::request_stop(
                    ui,
                    net_tx,
                    inflight,
                    None,
                    super::commands::StopSource::Esc,
                ),
                super::commands::StopResult::NoTarget
            ) {
                ui.toast = "当前没有可中断的运行".into();
            }
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            ui.notice_focus = None;
            insert_at(&mut ui.input, &mut ui.cursor, c);
            *hist_pos = None;
        }
        _ => {}
    }
    ui.cursor = attachments::snap_cursor(&ui.input, ui.cursor);
    false
}

/// 点折叠通知行：一下展开原文，再一下折回；同时记下选中，`t` 就能跳它的卡。
pub(super) fn click_notice(ui: &mut UiState, col: u16, row: u16) -> bool {
    let Some(hit) = ui
        .notice_marks
        .iter()
        .find(|hit| row == hit.y && col >= hit.x && col < hit.x.saturating_add(hit.w))
    else {
        return false;
    };
    let key = hit.key;
    if !ui.notice_open.remove(&key) {
        ui.notice_open.insert(key);
    }
    ui.notice_focus = Some(key);
    true
}

/// 折叠通知的键位：^o 一键展开/折回全部，`t` 跳选中通知的卡。
fn notice_key_event(ui: &mut UiState, key: &KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if ui.notice_open.is_empty() {
            ui.notice_open = ui
                .bubbles
                .iter()
                .filter(|bubble| super::transcript::is_notice(ui, bubble))
                .map(super::transcript::notice_key)
                .collect();
        } else {
            ui.notice_open.clear();
        }
        return true;
    }
    if key.code == KeyCode::Char('t')
        && key.modifiers.is_empty()
        && ui.input.is_empty()
        && ui.notice_focus.is_some()
    {
        let Some(focus) = ui.notice_focus else {
            return false;
        };
        let card = ui
            .bubbles
            .iter()
            .find(|bubble| super::transcript::notice_key(bubble) == focus)
            .map(|bubble| {
                if bubble.task_id.is_empty() {
                    rumi_core::protocol::legacy_task_id(&bubble.text)
                } else {
                    bubble.task_id.clone()
                }
            })
            .unwrap_or_default();
        ui.notice_focus = None;
        if card.is_empty() {
            ui.toast = "这条通知没有卡".into();
        } else {
            tasks::open_task(ui, &card);
        }
        return true;
    }
    false
}

pub(super) fn click_reply(ui: &mut UiState, col: u16, row: u16) -> bool {
    let Some(text) = ui
        .reply_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.text.clone())
    else {
        return false;
    };
    let rest = strip_reply(&ui.input);
    ui.input = if rest.is_empty() {
        format!("{text}\n")
    } else {
        format!("{text}\n{rest}")
    };
    ui.cursor = ui.input.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = "在回这句".into();
    true
}

pub(super) fn strip_reply(input: &str) -> String {
    let mut rest = input;
    loop {
        let (line, tail) = match rest.find('\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        if !rumi_core::protocol::is_quote_line(line) {
            return rest.to_string();
        }
        if tail.is_empty() {
            return String::new();
        }
        rest = tail;
    }
}

pub(super) fn click_name(ui: &mut UiState, col: u16, row: u16) {
    let Some(name) = ui
        .name_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.name.clone())
    else {
        return;
    };
    insert_mention(ui, &name);
}

pub(super) fn insert_mention(ui: &mut UiState, name: &str) {
    if name.is_empty() {
        return;
    }
    if let Some(Slot::At { start, end, .. }) = slot(&ui.input, ui.cursor) {
        apply_hit(
            ui,
            &Hit {
                show: format!("@{name}"),
                hint: String::new(),
                replace: format!("@{name} "),
                start,
                end,
            },
        );
        return;
    }
    let chars: Vec<char> = ui.input.chars().collect();
    let cursor = ui.cursor.min(chars.len());
    let lead = cursor > 0 && !chars[cursor - 1].is_whitespace();
    let tail = cursor == chars.len() || !chars[cursor].is_whitespace();
    let mut piece = String::new();
    if lead {
        piece.push(' ');
    }
    piece.push('@');
    piece.push_str(name);
    if tail {
        piece.push(' ');
    }
    let at = byte_at(&ui.input, cursor);
    ui.input.insert_str(at, &piece);
    ui.cursor = cursor + piece.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
}

pub(super) fn insert_at(s: &mut String, cursor: &mut usize, ch: char) {
    let at = byte_at(s, *cursor);
    s.insert(at, ch);
    *cursor += 1;
}

pub(super) fn delete_word(ui: &mut UiState) {
    if ui.cursor == 0 {
        return;
    }
    let chars: Vec<char> = ui.input.chars().collect();
    let mut i = ui.cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    if let Some(tag) = attachments::tags(&ui.input)
        .into_iter()
        .find(|tag| tag.range.start < i && i <= tag.range.end)
    {
        i = tag.range.start;
    } else {
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
    }
    let i = attachments::expand(&ui.input, i..ui.cursor).start;
    let start = byte_at(&ui.input, i);
    let end = byte_at(&ui.input, ui.cursor);
    ui.input.replace_range(start..end, "");
    ui.cursor = i;
}

pub(super) fn byte_at(s: &str, cursor: usize) -> usize {
    s.char_indices()
        .nth(cursor)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

pub(super) fn recall(ui: &mut UiState, history: &[String], pos: &mut Option<usize>, up: bool) {
    if history.is_empty() {
        return;
    }
    let next = match (*pos, up) {
        (None, true) => history.len() - 1,
        (Some(0), true) => 0,
        (Some(i), true) => i - 1,
        (None, false) => return,
        (Some(i), false) if i + 1 >= history.len() => {
            *pos = None;
            ui.input.clear();
            ui.cursor = 0;
            return;
        }
        (Some(i), false) => i + 1,
    };
    *pos = Some(next);
    ui.input = history[next].clone();
    ui.cursor = ui.input.chars().count();
}

pub(super) fn wheel(ui: &mut UiState, kind: MouseEventKind) {
    match kind {
        MouseEventKind::ScrollUp => {
            reset_hint(ui);
            scroll_by(ui, WHEEL, true);
        }
        MouseEventKind::ScrollDown => {
            reset_hint(ui);
            scroll_by(ui, WHEEL, false);
        }
        _ => {}
    }
}

pub(super) fn scroll_by(ui: &mut UiState, n: usize, up: bool) {
    if up {
        ui.follow = false;
        ui.scroll = ui.scroll.saturating_add(n.max(1));
    } else if ui.scroll <= n {
        ui.scroll = 0;
        ui.follow = true;
    } else {
        ui.scroll -= n;
    }
}

pub(super) fn spawn_keys(tx: mpsc::UnboundedSender<Note>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || loop {
        match crossterm::event::poll(Duration::from_millis(200)) {
            Ok(true) => {
                if let Ok(mut ev) = crossterm::event::read() {
                    if super::terminal::command_down() {
                        match &mut ev {
                            Event::Mouse(mouse) => mouse.modifiers.insert(KeyModifiers::SUPER),
                            Event::Key(key) => key.modifiers.insert(KeyModifiers::SUPER),
                            _ => {}
                        }
                    }
                    if let Event::Mouse(mouse) = &ev {
                        let scroll = matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        );
                        let pointer = matches!(
                            mouse.kind,
                            MouseEventKind::Down(MouseButton::Left)
                                | MouseEventKind::Drag(MouseButton::Left)
                                | MouseEventKind::Up(MouseButton::Left)
                        );
                        if !scroll && !pointer {
                            continue;
                        }
                    }
                    if tx.send(input_note(ev, clipboard::read)).is_err() {
                        break;
                    }
                }
            }
            Ok(false) => {
                if tx.is_closed() {
                    break;
                }
            }
            Err(_) => break,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::Task;
    use tokio::sync::mpsc::error::TryRecvError;

    #[test]
    fn strip_reply_removes_the_whole_quoted_block() {
        let draft = "> ↩ alice：第一句\n> 第二句\n\n我的问题";
        assert_eq!(strip_reply(draft), "\n我的问题");
        assert_eq!(strip_reply("> ↩ alice：一句\n"), "");
        assert_eq!(strip_reply("普通输入"), "普通输入");
    }

    fn mark_running_submission(ui: &mut UiState, job_id: &str) {
        super::super::activity::sending(ui, "fictional", true, "local-submission");
        super::super::activity::acknowledged(ui, "local-submission", Scope::Room);
        super::super::activity::settle_submission(ui, job_id, Scope::Room, None, Phase::Thinking);
    }

    fn task(id: &str, job_id: &str, status: &str) -> Task {
        Task {
            id: id.into(),
            job_id: job_id.into(),
            jobs: vec![job_id.into()],
            scope: Scope::Room,
            peer: None,
            from: "fiction-owner".into(),
            runner: "fiction-runner".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: "fiction-task".into(),
            status: status.into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 2,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: String::new(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        }
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn esc_interrupts_running_submission_without_exiting() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task(
            "fiction-task-bg",
            "fiction-task-bg-job",
            "running",
        )]);
        mark_running_submission(&mut ui, "j");
        let (tx, mut rx) = mpsc::channel(4);
        let mut hist = InputHist::default();
        let mut inflight = None;
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Esc, KeyModifiers::NONE),
            &mut hist,
            Some(&tx),
            &mut inflight
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::JobCancel { id, from: None } if id == "j"
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn ctrl_c_interrupts_running_submission_without_exiting() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task(
            "fiction-task-bg",
            "fiction-task-bg-job",
            "running",
        )]);
        mark_running_submission(&mut ui, "j");
        let (tx, mut rx) = mpsc::channel(4);
        let mut hist = InputHist::default();
        let mut inflight = None;
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut hist,
            Some(&tx),
            &mut inflight
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::JobCancel { id, from: None } if id == "j"
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn esc_on_current_page_does_not_stop_background_task_without_submission() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task(
            "fiction-task-bg",
            "fiction-task-bg-job",
            "running",
        )]);
        let (tx, mut rx) = mpsc::channel(4);
        let mut hist = InputHist::default();
        let mut inflight = None;
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Esc, KeyModifiers::NONE),
            &mut hist,
            Some(&tx),
            &mut inflight
        ));
        assert_eq!(ui.toast, "当前没有可中断的运行");
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn idle_ctrl_c_exits_even_with_a_draft() {
        let mut ui = super::super::tests::sample();
        ui.input = "fictional input".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = InputHist::default();
        let mut inflight = None;
        assert!(handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut hist,
            None,
            &mut inflight
        ));
        assert_eq!(ui.input, "fictional input");
    }

    #[test]
    fn idle_empty_ctrl_c_exits_immediately() {
        let mut ui = super::super::tests::sample();
        let mut hist = InputHist::default();
        let mut inflight = None;
        assert!(handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut hist,
            None,
            &mut inflight
        ));
    }

    #[test]
    fn ctrl_c_exits_even_when_text_is_selected() {
        let mut ui = super::super::tests::sample();
        ui.selectable_lines = vec!["selected".into()];
        ui.selection_anchor = Some((0, 0));
        ui.selection_end = Some((3, 0));
        assert!(handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut InputHist::default(),
            None,
            &mut None,
        ));
    }

    #[test]
    fn ctrl_c_stops_queued_submission_by_its_job_id() {
        let mut ui = super::super::tests::sample();
        super::super::activity::sending(&mut ui, "queued", true, "submission");
        ui.task_pool = Some(rumi_core::protocol::TaskPool {
            slots: vec![],
            devices: vec![],
            queued: 1,
            turns: vec![
                rumi_core::protocol::LiveTurn {
                    job_id: "other".into(),
                    submission_id: "other-submission".into(),
                },
                rumi_core::protocol::LiveTurn {
                    job_id: "queued-job".into(),
                    submission_id: "submission".into(),
                },
            ],
        });
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        ));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::JobCancel { id, .. } if id == "queued-job")
        );
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(ui.toast.contains("停止排队"));
    }

    #[test]
    fn ctrl_c_before_job_assignment_defers_stop_until_mapping_arrives() {
        let mut ui = super::super::tests::sample();
        super::super::activity::sending(&mut ui, "queued", true, "submission");
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        ui.task_pool = Some(rumi_core::protocol::TaskPool {
            slots: vec![],
            devices: vec![],
            queued: 1,
            turns: vec![rumi_core::protocol::LiveTurn {
                job_id: "queued-job".into(),
                submission_id: "submission".into(),
            }],
        });
        super::super::commands::send_pending_stop(&mut ui, Some(&tx));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::JobCancel { id, .. } if id == "queued-job")
        );
        super::super::commands::send_pending_stop(&mut ui, Some(&tx));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn persisted_history_roundtrip_keeps_latest_non_empty_items() {
        let data = crate::test_util::scratch();
        let mut items = Vec::new();
        for idx in 0..(INPUT_HISTORY_LIMIT + 8) {
            items.push(format!("  line-{idx}  "));
        }
        items.push(String::new());
        save_persisted_history(&data, &items);
        let loaded = load_persisted_history(&data);
        assert_eq!(loaded.len(), INPUT_HISTORY_LIMIT);
        assert_eq!(loaded.first().map(String::as_str), Some("line-8"));
        let last = format!("line-{}", INPUT_HISTORY_LIMIT + 7);
        assert_eq!(loaded.last().map(String::as_str), Some(last.as_str()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn ctrl_c_does_not_cancel_unrelated_progress_before_submission_mapping() {
        let mut ui = super::super::tests::sample();
        super::super::activity::sending(&mut ui, "queued", true, "submission");
        super::super::activity::settle_submission(&mut ui, "j", Scope::Room, None, Phase::Thinking);
        ui.task_pool = Some(rumi_core::protocol::TaskPool {
            slots: vec![],
            devices: vec![],
            queued: 0,
            turns: vec![rumi_core::protocol::LiveTurn {
                job_id: "j".into(),
                submission_id: "other-submission".into(),
            }],
        });
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(ui.toast.contains("等待提交分配"));
    }

    #[test]
    fn ctrl_c_stops_selected_queued_task() {
        let mut ui = super::super::tests::sample();
        ui.tasks
            .sync(vec![task("queued-task", "queued-job", "queued")]);
        ui.tasks.page = tasks::Page::Tasks;
        tasks::open_task(&mut ui, "queued-task");
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_key(
            &mut ui,
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        ));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskControl { id, action: rumi_core::protocol::TaskAction::Stop, .. } if id == "queued-task")
        );
    }
}
