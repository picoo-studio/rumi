//! input responsibility extracted from the event loop.

use super::*;
use std::path::{Path, PathBuf};

const INPUT_HISTORY_LIMIT: usize = 200;
/// 空闲时 Ctrl-C 的二次确认窗口：第一次只提示，窗口内再按一次才退。
const EXIT_CONFIRM_WAIT: Duration = Duration::from_secs(3);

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

fn chat_input_active(ui: &UiState) -> bool {
    ui.tasks.page == tasks::Page::Current || tasks::detail_chat_input_active(ui)
}

pub(super) fn apply_paste(ui: &mut UiState, content: Result<clipboard::Content, String>) {
    if ui.focus.open {
        return;
    }
    if ui.rumination.open {
        match content {
            Ok(clipboard::Content::Text(text)) => {
                super::rumination::paste(&mut ui.rumination, &text)
            }
            Ok(clipboard::Content::Image(_)) => ui.toast = "思考云只接受文本词条".into(),
            Err(error) => ui.toast = error,
        }
        return;
    }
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
    if !chat_input_active(ui) {
        if tasks::task_focused(ui) {
            match content {
                Ok(clipboard::Content::Text(text)) => tasks::answer_paste(ui, &text),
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
    let runner = match agent_route(ui, &text) {
        Some(AgentRoute::Bad(e)) => {
            ui.toast = e;
            return false;
        }
        Some(AgentRoute::Mine) => None,
        Some(AgentRoute::Peer(peer)) => Some(peer),
        Some(AgentRoute::Rumi) | None => Some(RUMI.into()),
    };
    let id = super::activity::message_id();
    let msg = ClientMsg::Ask {
        text: text.clone(),
        to: None,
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
    super::activity::sending(ui, &text, &id);
    ui.pending_send.push_back(PendingSend { id, text });
    ui.input.clear();
    ui.images.clear();
    ui.cursor = 0;
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = "图片消息已发送".into();
    false
}

/// Ctrl-C 且不带 SUPER/SHIFT：退出确认的触发键，其余输入一律视为取消。
fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::SHIFT)
        && key.code == KeyCode::Char('c')
}

/// 待确认退出还剩多久；主循环拿它和别的 deadline 取最近的一个。
pub(super) fn exit_confirm_wait(ui: &UiState) -> Option<Duration> {
    ui.exit_confirm
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

/// 到点清掉待确认退出。返回是否真的清过，调用方据此重绘。
pub(super) fn expire_exit_confirm(ui: &mut UiState) -> bool {
    let Some(deadline) = ui.exit_confirm else {
        return false;
    };
    if Instant::now() < deadline {
        return false;
    }
    ui.exit_confirm = None;
    true
}

pub(super) fn handle_key(
    ui: &mut UiState,
    ev: Event,
    hist: &mut InputHist,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    // 除了 Ctrl-C 自己，任何按键或鼠标动作都取消「待确认退出」：
    // 用户改过别的东西之后，不该被下一次 Ctrl-C 直接带走。
    if !matches!(&ev, Event::Key(key) if is_ctrl_c(key)) {
        ui.exit_confirm = None;
    }
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Release => {
            hist.one_shot.release(key);
            false
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key.kind == KeyEventKind::Press && key.modifiers == KeyModifiers::CONTROL {
                match key.code {
                    KeyCode::Char('t') => {
                        ui.rumination.open = false;
                        ui.focus.toggle(net_tx);
                        return false;
                    }
                    KeyCode::Char('r') => {
                        ui.focus.open = false;
                        super::rumination::toggle(ui, net_tx);
                        return false;
                    }
                    KeyCode::Char('f') if !ui.focus.open && !ui.rumination.open => {
                        super::focus::toggle_pin(ui);
                        return false;
                    }
                    _ => {}
                }
            }
            if ui.focus.open && !is_ctrl_c(&key) {
                if key.modifiers.is_empty() {
                    super::focus::key(ui, key.code);
                }
                return false;
            }
            if ui.rumination.open {
                if key.kind == KeyEventKind::Press
                    && key.code == KeyCode::Char('o')
                    && key.modifiers.is_empty()
                    && super::rumination::open_finding_source(ui)
                {
                    return false;
                }
                super::rumination::key(&mut ui.rumination, key, net_tx);
                return false;
            }
            if is_ctrl_c(&key) {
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
                // 没有可停的东西：Ctrl-C 是退出请求，第一次只提示，窗口内第二次才退。
                let now = Instant::now();
                match ui.exit_confirm {
                    Some(deadline) if now < deadline => {
                        ui.exit_confirm = None;
                        return true;
                    }
                    _ => {
                        ui.exit_confirm = Some(now + EXIT_CONFIRM_WAIT);
                        ui.toast = "再按一次 Ctrl-C 退出".into();
                        return false;
                    }
                }
            }
            if is_copy_key(&key) && copy_chat(ui, copy_text) {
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
        Event::Mouse(mouse) if ui.focus.open => {
            super::focus::mouse(&mut ui.focus, mouse.kind);
            false
        }
        Event::Mouse(mouse) if ui.rumination.open => {
            super::rumination::mouse(&mut ui.rumination, mouse, net_tx);
            false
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
                MouseEventKind::Down(MouseButton::Left) => {
                    let inside = frame::in_transcript(ui, mouse.column, mouse.row);
                    ui.selection_anchor = inside.then_some((mouse.column, mouse.row));
                    ui.selection_end = ui.selection_anchor;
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
                        && (super::progress::click(ui, mouse.column, mouse.row)
                            || tasks::click(ui, net_tx, mouse.column, mouse.row)
                            || term_links::click(ui, net_tx, mouse.column, mouse.row))
                    {
                        return false;
                    }
                    if !moved
                        && frame::in_transcript(ui, mouse.column, mouse.row)
                        && !hand_error(ui, net_tx, mouse.column, mouse.row)
                        && !click_notice(ui, mouse.column, mouse.row)
                        && !click_link(ui, net_tx, mouse.column, mouse.row)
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
            if ui.focus.open
                || ui.rumination.open
                || term_links::confirmation_pending(ui)
                || term_links::drawer_open(ui)
                || super::progress::open(ui) =>
        {
            apply_paste(ui, Ok(clipboard::Content::Text(text)));
            false
        }
        Event::Paste(text) if !chat_input_active(ui) => {
            tasks::answer_paste(ui, &text);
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

fn selected_chat_text(ui: &UiState) -> Option<String> {
    let (start, end) = ui.selection_anchor.zip(ui.selection_end)?;
    if start == end {
        return None;
    }
    frame::selected_text(ui, start, end).filter(|text| !text.is_empty())
}

fn copy_selection(ui: &mut UiState) {
    if let Some(text) = selected_chat_text(ui) {
        copy_text(ui, text, "已复制选中文案");
    }
}

fn copy_chat(ui: &mut UiState, copy: impl FnOnce(&mut UiState, String, &str)) -> bool {
    if term_links::confirmation_pending(ui)
        || term_links::drawer_open(ui)
        || super::progress::open(ui)
    {
        return false;
    }
    if let Some(text) = selected_chat_text(ui) {
        copy(ui, text, "已复制选中文案");
        return true;
    }
    if !chat_input_active(ui) {
        return false;
    }
    if !ui.input.is_empty() {
        copy(ui, ui.input.clone(), "已复制输入内容");
    }
    true
}

fn copy_text(ui: &mut UiState, text: String, success: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => ui.toast = success.into(),
        Err(e) => ui.toast = format!("复制失败: {e}"),
    }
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
        if ui.tasks.page != tasks::Page::Tasks {
            return;
        }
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
        let note_chat = tasks::notes_chat_mode(ui);
        // 底栏「更多操作」要先吃 Alt：否则 Alt+字会被追问行当文本收下。
        if tasks::task_focused(ui) && tasks::alt_hints_key(ui, key) {
            return false;
        }
        if tasks::task_focused(ui) && tasks::answer_key_event(ui, key, net_tx) {
            return false;
        }
        if tasks::task_focused(ui)
            && (!note_chat || super::task_followup::focused(ui))
            && super::task_followup::key(ui, key, net_tx)
        {
            return false;
        }
        if tasks::note_focused(ui) && !note_chat && tasks::notes_search_key(ui, key) {
            return false;
        }
        match key.code {
            KeyCode::BackTab if !note_chat || hits(ui).is_empty() => {
                tasks::toggle_back(ui);
                refresh_task_pages(ui);
                return false;
            }
            KeyCode::Tab
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && (!note_chat || hits(ui).is_empty()) =>
            {
                tasks::toggle(ui);
                refresh_task_pages(ui);
                return false;
            }
            KeyCode::Up => {
                if !note_chat {
                    tasks::move_selection(ui, -1);
                    return false;
                }
            }
            KeyCode::Down => {
                if !note_chat {
                    tasks::move_selection(ui, 1);
                    return false;
                }
            }
            KeyCode::Left if key.modifiers.is_empty() => {
                if ui.input.trim().is_empty() {
                    tasks::horizontal_pane_key(ui, false);
                    return false;
                }
            }
            KeyCode::Right if key.modifiers.is_empty() => {
                if ui.input.trim().is_empty() {
                    tasks::horizontal_pane_key(ui, true);
                    return false;
                }
            }
            KeyCode::Esc if note_chat => {
                tasks::leave_notes_chat(ui);
                return false;
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Esc => {}
            KeyCode::Home | KeyCode::End if !note_chat && tasks::cron_focused(ui) => {
                cron::key(ui, key.code);
                return false;
            }
            _ if !tasks::task_focused(ui) && !note_chat => {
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
                        | KeyCode::Char(' ')
                            if !note_chat =>
                        {
                            ui.toast = "笔记只读".into();
                        }
                        _ => {}
                    }
                }
                return false;
            }
            KeyCode::Char('n' | 'N') if !note_chat => {
                tasks::begin_compose(ui, String::new());
                return false;
            }
            KeyCode::Char('o' | 'O') if !note_chat && key.modifiers.is_empty() => {
                tasks::open_external_in_terminal_key(ui);
                return false;
            }
            KeyCode::Char(' ') if !note_chat && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle_key(ui, net_tx);
                return false;
            }
            KeyCode::Char('d' | 'D') if !note_chat => {
                tasks::delete_key(ui, net_tx);
                return false;
            }
            KeyCode::Char('r' | 'R') if !note_chat && key.modifiers.is_empty() => {
                tasks::begin_reassign(ui);
                return false;
            }
            KeyCode::Char('e') if !note_chat && key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_goal(ui);
                }
                return false;
            }
            KeyCode::Char('t' | 'T') if !note_chat && key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_thinking(ui);
                }
                return false;
            }
            KeyCode::Char('v' | 'V') if !note_chat && key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_events(ui);
                }
                return false;
            }
            KeyCode::Enter if !note_chat && ui.input.trim().is_empty() && tasks::enter_key(ui) => {
                return false;
            }
            KeyCode::Char('g') if !note_chat && key.modifiers.is_empty() => {
                if !tasks::enter_key(ui) {
                    ui.toast = "这条不是定时任务".into();
                }
                return false;
            }
            _ if !note_chat => return false,
            _ => {}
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

/// 点聊天正文里的可点词条：任务号跳卡、笔记全名跳篇、AIDE 会话号开会话页。
pub(super) fn click_link(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    col: u16,
    row: u16,
) -> bool {
    let Some(link) = ui
        .link_marks
        .iter()
        .find(|hit| row == hit.y && col >= hit.x && col < hit.x.saturating_add(hit.w))
        .map(|hit| hit.link.clone())
    else {
        return false;
    };
    // 任务与笔记都住在 Ruminations 页：先切页再跳，点完直接看到落点。
    // 网址与 AIDE 会话只交给外部打开，不打断当前对话。
    if matches!(
        link.kind,
        super::dictionary::LinkKind::Note | super::dictionary::LinkKind::Task
    ) {
        tasks::set_page(ui, tasks::Page::Tasks);
    }
    tasks::follow_dict_link(ui, net_tx, &link);
    true
}

/// 折叠通知的键位：^o 一键展开/折回全部，`t` 跳选中通知的卡。
fn notice_key_event(ui: &mut UiState, key: &KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if ui.notice_open.is_empty() {
            let keys = {
                let index = super::progress::TaskIndex::new(ui);
                ui.bubbles
                    .iter()
                    .filter(|bubble| super::transcript::is_notice(ui, &index, bubble))
                    // 追问回执不接展开控件：^o 不把它算进展开清单（定案）。
                    .filter(|bubble| !super::transcript::followup_notice(bubble))
                    .map(|bubble| super::transcript::notice_key(&index, bubble))
                    .chain(
                        ui.bubbles
                            .iter()
                            .filter_map(super::transcript::turn_details_key),
                    )
                    .collect()
            };
            ui.notice_open = keys;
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
        if ui
            .bubbles
            .iter()
            .any(|bubble| super::transcript::turn_details_key(bubble) == Some(focus))
        {
            return false;
        }
        let card = {
            let index = super::progress::TaskIndex::new(ui);
            ui.bubbles
                .iter()
                .find(|bubble| super::transcript::notice_key(&index, bubble) == focus)
                .map(|bubble| super::transcript::notice_card(&index, bubble))
                .unwrap_or_default()
        };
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

    #[test]
    fn focused_reflection_opens_on_the_pin_not_the_task_now_selected() {
        use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
        let data =
            std::env::temp_dir().join(format!("rumi-focus-input-{}", rumi_core::protocol::nid()));
        let mut ui = bare("tester");
        for id in ["first", "second"] {
            task::save(
                &data,
                &TaskRecord {
                    id: id.into(),
                    goal: id.into(),
                    source: TaskSource {
                        from: ui.name.clone(),
                        ..TaskSource::default()
                    },
                    scope: "room".into(),
                    status: TaskStatus::Running,
                    ..TaskRecord::default()
                },
            )
            .unwrap();
        }
        ui.tasks.sync(task::view(&data, &[], &ui.name));
        tasks::open_task(&mut ui, "first");
        let (tx, mut rx) = mpsc::channel(8);
        let mut history = InputHist::default();
        let mut press = |ui: &mut UiState, ch| {
            handle_key(
                ui,
                Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)),
                &mut history,
                Some(&tx),
                &mut None,
            );
        };
        press(&mut ui, 't');
        assert!(ui.focus.open);
        assert!(rx.try_recv().is_err());
        press(&mut ui, 't');
        press(&mut ui, 'f');
        assert_eq!(ui.focus.task_id(), Some("first"));
        assert!(super::super::status::hint(&ui, 100)
            .to_string()
            .contains("焦点 first"));
        tasks::open_task(&mut ui, "second");
        press(&mut ui, 'r');
        assert!(ui.rumination.open);
        while let Ok(message) = rx.try_recv() {
            assert!(!matches!(message, ClientMsg::ReflectFocus { .. }));
        }
        press(&mut ui, 't');
        assert!(ui.focus.open);
        assert!(!ui.rumination.open);
        assert!(
            matches!(rx.try_recv(), Ok(ClientMsg::ReflectFocus { task_id, .. }) if task_id == "first")
        );
        press(&mut ui, 't');
        press(&mut ui, 't');
        assert!(ui.focus.open);
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn rumination_shortcuts_toggle_without_taking_over_composer_letters() {
        let mut ui = bare("tester");
        let mut history = InputHist::default();
        let mut inflight = None;
        let mut press = |code, modifiers| {
            handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(code, modifiers)),
                &mut history,
                None,
                &mut inflight,
            );
            (ui.rumination.open, ui.input.clone())
        };
        assert_eq!(
            press(KeyCode::Char('m'), KeyModifiers::NONE),
            (false, "m".into())
        );
        assert_eq!(
            press(KeyCode::Char('r'), KeyModifiers::NONE),
            (false, "mr".into())
        );
        assert_eq!(
            press(KeyCode::F(6), KeyModifiers::NONE),
            (false, "mr".into())
        );
        assert_eq!(
            press(KeyCode::Char('r'), KeyModifiers::CONTROL),
            (true, "mr".into())
        );
        assert_eq!(
            press(KeyCode::Char('r'), KeyModifiers::CONTROL),
            (false, "mr".into())
        );
    }

    fn note_chat_ui() -> UiState {
        let mut ui = bare("tester");
        tasks::set_page(&mut ui, tasks::Page::Tasks);
        ui.tasks.focus = tasks::ListFocus::Notes;
        ui.tasks.notes.selected = Some("demo-note".into());
        tasks::horizontal_pane_key(&mut ui, false);
        assert!(tasks::notes_chat_mode(&ui));
        ui
    }

    #[test]
    fn send_tab_refreshes_tasks_only_when_entering_the_task_page() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "hello".into();
        ui.cursor = 5;
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let mut one_shot = OneShotKeys::default();
        let (tx, mut rx) = mpsc::channel(8);

        for code in [KeyCode::Enter, KeyCode::Tab, KeyCode::BackTab] {
            assert!(!room_key_tracked(
                &mut ui,
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut history,
                &mut hist_pos,
                Some(&tx),
                &mut inflight,
                &mut one_shot,
            ));
        }
        assert!(ui.tasks.page == tasks::Page::Current);
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Say { .. })));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Tasks)));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Crons)));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::DeletedTasks)));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn notes_chat_allows_char_input() {
        let mut ui = note_chat_ui();
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let mut one_shot = OneShotKeys::default();

        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            None,
            &mut inflight,
            &mut one_shot,
        );

        assert!(!quit);
        assert_eq!(ui.input, "a");
        assert_eq!(ui.cursor, 1);
    }

    #[test]
    fn detail_chat_uses_current_editing_and_paste_in_all_sections() {
        for focus in [
            tasks::ListFocus::Tasks,
            tasks::ListFocus::Cron,
            tasks::ListFocus::Notes,
        ] {
            let mut ui = note_chat_ui();
            ui.tasks.focus = focus;
            let mut history = InputHist::default();
            let mut inflight = None;
            apply_paste(&mut ui, Ok(clipboard::Content::Text("first".into())));
            ui.cursor = 0;
            for event in [
                Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
                Event::Paste("last\r\nend".into()),
            ] {
                assert!(!handle_key(
                    &mut ui,
                    event,
                    &mut history,
                    None,
                    &mut inflight
                ));
            }
            assert_eq!(ui.input, "first\n\nlast\nend");
            assert_eq!(composer::lines(&ui, 80).len(), 4);
            assert!(ui.pending_send.is_empty());
            assert!(tasks::notes_chat_mode(&ui));
        }
    }

    #[test]
    fn detail_chat_tab_completes_before_switching_page() {
        let mut ui = note_chat_ui();
        ui.input = "/na".into();
        ui.cursor = 3;
        let mut history = InputHist::default();
        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            &mut history,
            None,
            &mut None,
        ));
        assert_eq!(ui.input, "/name ");
        assert!(tasks::notes_chat_mode(&ui));
    }

    #[test]
    fn detail_chat_copy_prefers_selection_then_copies_multiline_draft() {
        let mut ui = note_chat_ui();
        ui.input = "first\nsecond".into();
        ui.transcript_origin = (127, 2);
        ui.transcript_size = (8, 1);
        ui.selectable_lines = vec!["history".into()];
        ui.selection_anchor = Some((127, 2));
        ui.selection_end = Some((134, 2));
        let mut copied = String::new();
        assert!(copy_chat(&mut ui, |_, text, _| copied = text));
        assert_eq!(copied, "history");
        ui.selection_anchor = None;
        ui.selection_end = None;
        assert!(copy_chat(&mut ui, |_, text, _| copied = text));
        assert_eq!(copied, "first\nsecond");
        assert_eq!(ui.input, copied);
    }

    #[test]
    fn notes_chat_enter_submits_like_current() {
        let mut ui = note_chat_ui();
        ui.input = "hello".into();
        ui.cursor = 5;
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let mut one_shot = OneShotKeys::default();
        let (tx, mut rx) = mpsc::channel(8);

        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            Some(&tx),
            &mut inflight,
            &mut one_shot,
        );

        assert!(!quit);
        assert!(ui.input.is_empty());
        assert_eq!(ui.cursor, 0);
        assert_eq!(history, vec!["hello".to_string()]);
        assert!(ui.pending_send.back().is_some_and(|p| p.text == "hello"));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Say { .. })));
    }

    #[test]
    fn notes_chat_esc_leaves_fullscreen_chat() {
        let mut ui = note_chat_ui();
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let mut one_shot = OneShotKeys::default();

        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            None,
            &mut inflight,
            &mut one_shot,
        );

        assert!(!quit);
        assert!(!tasks::notes_chat_mode(&ui));
    }
}
