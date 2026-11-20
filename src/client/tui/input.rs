//! input responsibility extracted from the event loop.

use super::*;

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
        match content {
            Ok(clipboard::Content::Text(text)) => {
                if !tasks::merge_paste(ui, &text) {
                    tasks::answer_paste(ui, &text);
                }
            }
            Ok(clipboard::Content::Image(_)) => ui.toast = "确认回答只接受文本".into(),
            Err(error) => ui.toast = error,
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
    if ui.tasks.page == tasks::Page::Cron {
        ui.toast = match content {
            Err(error) => error,
            Ok(_) => "Cron 页不接受输入；Tab 返回对话管理".into(),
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
    if let Err(e) = crate::wire::frame_of(&msg) {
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
            if is_copy_key(&key) && copy_selection(ui) {
                return false;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                if inflight.is_some()
                    || ui.queued > 0
                    || ui
                        .task_pool
                        .as_ref()
                        .is_some_and(|pool| pool.slots.iter().any(Option::is_some))
                {
                    stop_job(inflight);
                    ui.stop_queued = true;
                    ui.toast = "Ctrl-C 已停".into();
                    return false;
                }
                return true;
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
                        && !click_reply(ui, mouse.column, mouse.row)
                    {
                        click_name(ui, mouse.column, mouse.row);
                    }
                }
                _ => {
                    if !tasks::wheel(ui, mouse.column, mouse.row, mouse.kind) {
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
        Event::Paste(text) if ui.tasks.page == tasks::Page::Cron => {
            apply_paste(ui, Ok(clipboard::Content::Text(text)));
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

#[cfg(test)]
pub(super) fn room_key(
    ui: &mut UiState,
    key: KeyEvent,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    room_key_tracked(
        ui,
        key,
        history,
        hist_pos,
        net_tx,
        inflight,
        &mut OneShotKeys::default(),
    )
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
    if ui.tasks.page == tasks::Page::Cron {
        match key.code {
            KeyCode::BackTab => {
                tasks::toggle_back(ui);
                return false;
            }
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle(ui);
                return false;
            }
            code @ (KeyCode::Up | KeyCode::Down)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                cron::key(ui, code);
                return false;
            }
            KeyCode::Enter => {
                cron::key(ui, KeyCode::Enter);
                return false;
            }
            KeyCode::Char(' ')
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                if one_shot.press(key) {
                    cron::toggle_key(ui, net_tx);
                }
                return false;
            }
            KeyCode::Esc => {}
            _ => return false,
        }
    }
    if ui.tasks.page == tasks::Page::Tasks {
        if matches!(key.code, KeyCode::Char('g' | 'G'))
            && key
                .modifiers
                .intersects(KeyModifiers::SUPER | KeyModifiers::CONTROL)
        {
            if key.kind == KeyEventKind::Press {
                tasks::begin_merge(ui);
            }
            return false;
        }
        if tasks::answer_key_event(ui, key, net_tx) {
            return false;
        }
        match key.code {
            KeyCode::BackTab => {
                tasks::toggle_back(ui);
                return false;
            }
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle(ui);
                return false;
            }
            KeyCode::Char('n' | 'N') => {
                tasks::begin_compose(ui, false, String::new());
                return false;
            }
            KeyCode::Char('c' | 'C') if key.modifiers.is_empty() => {
                tasks::continue_key(ui);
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
            KeyCode::Char('e') if key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_goal(ui);
                }
                return false;
            }
            KeyCode::Char('v') if key.modifiers.is_empty() => {
                if one_shot.press(key) {
                    tasks::toggle_evidence(ui);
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
            KeyCode::Esc if tasks::clear_marks(ui) => return false,
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Esc => {}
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
            stop_job(inflight);
            ui.stop_side = true;
            ui.toast = "Esc 已停".into();
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_at(&mut ui.input, &mut ui.cursor, c);
            *hist_pos = None;
        }
        _ => {}
    }
    ui.cursor = attachments::snap_cursor(&ui.input, ui.cursor);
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
    let Some(rest) = input.strip_prefix("↩ ") else {
        return input.to_string();
    };
    match rest.find('\n') {
        Some(i) => rest[i + 1..].to_string(),
        None => String::new(),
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
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn iterm_one_shot_shortcuts_accept_a_new_press_after_release() {
        let mut keys = OneShotKeys {
            track_releases: true,
            ..Default::default()
        };
        for ch in [' ', 'e', 'v'] {
            let press = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
            assert!(keys.press(press));
            assert!(!keys.press(press));
            keys.release(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ));
            assert!(keys.press(press));
            keys.release(press);
        }
    }

    #[test]
    fn ctrl_c_in_idle_composer_exits() {
        let mut ui = sample();
        ui.input = "draft".into();
        ui.queued = 0;
        ui.task_pool = None;
        assert!(handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut InputHist::default(),
            None,
            &mut None,
        ));
    }

    #[test]
    fn ime_commit_is_inserted_without_release_events() {
        let mut ui = sample();
        let mut history = InputHist::default();
        let mut inflight = None;
        for ch in ['z', 'h', 'o', 'n', 'g'] {
            assert!(!handle_key(
                &mut ui,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                )),
                &mut history,
                None,
                &mut inflight,
            ));
        }
        for key in [
            KeyEvent::new(KeyCode::Char('中'), KeyModifiers::NONE),
            KeyEvent::new_with_kind(
                KeyCode::Char(' '),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
        ] {
            assert!(!handle_key(
                &mut ui,
                Event::Key(key),
                &mut history,
                None,
                &mut inflight,
            ));
        }
        assert_eq!(ui.input, "中");
    }

    #[test]
    fn pending_shortcut_opens_blocked_tasks_without_rich_questions() {
        for kind in ["no-question", "simple-question", "mixed"] {
            let mut ui = sample();
            let mut task =
                term_links::sample_task("pending", "alice", term_links::sample_question());
            if kind == "simple-question" {
                let question = &mut task.confirmation.as_mut().unwrap().question;
                question.title.clear();
                question.default_option = None;
                question.explanations.clear();
                for option in &mut question.options {
                    option.cost.clear();
                    option.explanation = None;
                }
            } else {
                task.confirmation = None;
            }
            let mut records = vec![task];
            if kind == "mixed" {
                records.push(term_links::sample_task(
                    "rich",
                    "alice",
                    term_links::sample_question(),
                ));
            }
            ui.tasks.sync(records);
            assert!(status::hint(&ui, 100).to_string().contains("g 待决"));
            let (tx, mut rx) = mpsc::channel(1);
            handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
                &mut InputHist::default(),
                Some(&tx),
                &mut None,
            );
            assert!(ui.tasks.page == tasks::Page::Tasks, "{kind}");
            assert_eq!(ui.tasks.selected_id(), Some("pending"), "{kind}");
            assert!(ui.input.is_empty());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn pending_shortcut_preserves_typing_and_matches_current_view() {
        let mut ui = sample();
        let mut task = term_links::sample_task("private", "alice", term_links::sample_question());
        task.scope = Scope::Dm;
        task.peer = Some("bob".into());
        ui.tasks.sync(vec![task]);
        let g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        assert!(!status::hint(&ui, 100).to_string().contains("待决"));
        press(&mut ui, g);
        assert_eq!(ui.input, "g");
        assert!(!term_links::drawer_open(&ui));

        ui.view = View::Dm("bob".into());
        ui.input = "草稿".into();
        ui.cursor = 2;
        let hint = status::hint(&ui, 100).to_string();
        assert!(hint.contains("待决 1"), "{hint}");
        assert!(!hint.contains("g 待决"), "{hint}");
        press(&mut ui, g);
        assert_eq!(ui.input, "草稿g");
        assert!(!term_links::drawer_open(&ui));

        ui.input.clear();
        ui.cursor = 0;
        press(&mut ui, g);
        assert!(term_links::drawer_open(&ui));
        press(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!term_links::drawer_open(&ui));
        assert!(ui.tasks.page == tasks::Page::Current);
    }

    #[test]
    fn pending_shortcut_keeps_rich_lists_scoped_across_view_changes() {
        let mut ui = sample();
        let room = term_links::sample_task("room", "alice", term_links::sample_question());
        let mut private = room.clone();
        private.id = "private".into();
        private.title = "私信待决".into();
        private.scope = Scope::Dm;
        private.peer = Some("bob".into());
        ui.tasks.sync(vec![room, private]);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        for view in [View::Room, View::Dm("bob".into()), View::Room] {
            let private = matches!(view, View::Dm(_));
            ui.view = view;
            press(
                &mut ui,
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            );
            terminal.draw(|frame| frame::draw(frame, &mut ui)).unwrap();
            let shown = frame_text(&terminal);
            assert!(shown.contains("待决清单 · 1 个"), "{shown}");
            assert_eq!(shown.contains("私信待决"), private, "{shown}");
            assert_eq!(ui.term_links.pending_count(), 1);
            press(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(!term_links::drawer_open(&ui));
        }
    }

    #[test]
    fn pending_shortcut_hint_gates_drafts_and_hidden_panel_has_no_mouse_target() {
        for images in [false, true] {
            let mut ui = sample();
            let mut task =
                term_links::sample_task("pending", "alice", term_links::sample_question());
            task.confirmation = None;
            ui.tasks.sync(vec![task]);
            if images {
                ui.images.push(image());
            } else {
                ui.input = "草稿".into();
                ui.cursor = 2;
            }
            for toast in ["", "保留提示"] {
                ui.toast = toast.into();
                let hint = status::hint(&ui, 100).to_string();
                assert!(hint.contains("待决 1"), "{hint}");
                assert!(!hint.contains("g 待决"), "{hint}");
            }
            press(
                &mut ui,
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            );
            assert_eq!(ui.input, if images { "g" } else { "草稿g" });
            let draft = ui.input.clone();
            let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| frame::draw(frame, &mut ui)).unwrap();
            let pending_x = (0..80)
                .find(|x| terminal.backend().buffer()[(*x, 23)].symbol() == "待")
                .unwrap();
            handle_key(
                &mut ui,
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                    column: pending_x,
                    row: 23,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut InputHist::default(),
                None,
                &mut None,
            );
            assert!(ui.tasks.page == tasks::Page::Current);
            assert_eq!(ui.tasks.selected_id(), None);
            assert_eq!(ui.input, draft);
            assert_eq!(ui.images.len(), usize::from(images));
        }
    }

    #[test]
    fn shift_enter_inserts_at_unicode_cursor_without_submitting() {
        for (text, cursor, expected) in [
            ("", 0, "\n"),
            ("ab", 0, "\nab"),
            ("ab", 2, "ab\n"),
            ("前🙂后", 2, "前🙂\n后"),
            ("前\n后", 2, "前\n\n后"),
            ("/he", 3, "/he\n"),
            ("@b", 2, "@b\n"),
        ] {
            let mut ui = sample();
            ui.input = text.into();
            ui.cursor = cursor;
            ui.comp_key = text.into();
            let mut hist = InputHist {
                items: vec!["旧消息".into()],
                pos: Some(0),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(4);
            assert!(!handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
                &mut hist,
                Some(&tx),
                &mut None,
            ));
            assert_eq!(ui.input, expected, "{text}");
            assert_eq!(ui.cursor, cursor + 1, "{text}");
            assert!(ui.comp_key.is_empty());
            assert_eq!(hist.pos, None);
            assert_eq!(hist.items, vec!["旧消息"]);
            assert!(ui.pending_send.is_empty());
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn image_paths_send_original_references_and_retain_failed_drafts() {
        for raw in [
            "/tmp/截图.png",
            "'/tmp/中文 名称.png'",
            "看 /tmp/a.png 和 /tmp/b.png",
            "\"/tmp/a.png\"\"/tmp/b.png\"",
            "'/tmp/中文 名称.png'/tmp/b.png",
        ] {
            let mut ui = sample();
            paste_text(&mut ui, raw);
            let original_cursor = ui.cursor;
            press(&mut ui, enter());
            assert_eq!(ui.input, raw);
            assert_eq!(ui.cursor, original_cursor);
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(ClientMsg::Rename {
                name: "test".into(),
            })
            .unwrap();
            room_key(
                &mut ui,
                enter(),
                &mut Vec::new(),
                &mut None,
                Some(&tx),
                &mut None,
            );
            assert_eq!(ui.input, raw);
            rx.try_recv().unwrap();
            room_key(
                &mut ui,
                enter(),
                &mut Vec::new(),
                &mut None,
                Some(&tx),
                &mut None,
            );
            assert!(
                matches!(rx.try_recv().unwrap(), ClientMsg::Say { text, ask: true, .. } if text == raw)
            );
            assert!(ui.input.is_empty());
        }
    }

    #[test]
    fn shift_enter_preserves_images_and_plain_enter_sends_multiline_draft() {
        let mut ui = sample();
        ui.input = "前后".into();
        ui.cursor = 1;
        ui.images.push(image());
        let mut hist = InputHist::default();
        let (tx, mut rx) = mpsc::channel(4);
        handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert_eq!(ui.input, "前\n后");
        assert_eq!(ui.images, vec![image()]);
        assert!(hist.items.is_empty());
        assert!(ui.pending_send.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let rendered = frame_text(&term);
        assert!(rendered.contains('前'), "{rendered}");
        assert!(rendered.contains('后'), "{rendered}");
        assert!(!rendered.contains("前后"), "{rendered}");
        assert!(rendered.contains("[📷 clipboard-1.png]"), "{rendered}");

        handle_key(
            &mut ui,
            Event::Key(enter()),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Ask { text, images, .. } if text == "前\n后" && images == vec![image()]
        ));
        assert_eq!(hist.items, vec!["前\n后"]);
        assert!(ui.input.is_empty());
        assert!(ui.images.is_empty());
    }

    #[test]
    fn consecutive_path_pastes_separate_references_and_send_both_unchanged() {
        for (first, second) in [
            ("/tmp/a.png", "/tmp/b.png"),
            ("\"/tmp/a.png\"", "\"/tmp/b.png\""),
            ("'/tmp/中文 名称.png'", "/tmp/中文\\ 名称.png"),
            ("/tmp/my images/a.png", "~/Pictures/b.png"),
        ] {
            for separator in ["", " ", "\n"] {
                let mut ui = sample();
                let mut hist = InputHist::default();
                let (tx, mut rx) = mpsc::channel(1);
                for text in [first, separator, second] {
                    handle_key(
                        &mut ui,
                        Event::Paste(text.into()),
                        &mut hist,
                        Some(&tx),
                        &mut None,
                    );
                }
                let separator = if separator.is_empty() { " " } else { separator };
                let expected = format!("{first}{separator}{second}");
                assert_eq!(ui.input, expected);
                assert_eq!(attachments::tags(&ui.input).len(), 2);
                assert_eq!(ui.cursor, expected.chars().count());
                assert!(rx.try_recv().is_err());
                handle_key(
                    &mut ui,
                    Event::Key(enter()),
                    &mut hist,
                    Some(&tx),
                    &mut None,
                );
                assert!(matches!(
                    rx.try_recv().unwrap(),
                    ClientMsg::Say { text, ask: true, .. } if text == expected
                ));
                assert_eq!(hist.items, vec![expected]);
                assert!(ui.input.is_empty());
            }
        }
    }

    #[test]
    fn path_pastes_at_start_and_between_tags_keep_each_reference_editable() {
        let mut ui = sample();
        paste_text(&mut ui, "/tmp/b.png");
        ui.cursor = 0;
        apply_paste(&mut ui, Ok(clipboard::Content::Text("/tmp/a.png".into())));
        assert_eq!(ui.input, "/tmp/a.png /tmp/b.png");
        assert_eq!(ui.cursor, "/tmp/a.png".chars().count());
        paste_text(&mut ui, "'/tmp/中文 名称.png'");
        assert_eq!(ui.input, "/tmp/a.png '/tmp/中文 名称.png' /tmp/b.png");
        assert_eq!(attachments::tags(&ui.input).len(), 3);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(ui.input, "/tmp/a.png  /tmp/b.png");
        assert_eq!(attachments::tags(&ui.input).len(), 2);
        ui.cursor = ui.input.chars().count();
        press(&mut ui, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        press(&mut ui, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(ui.input, "/tmp/a.png  ");
        assert_eq!(attachments::tags(&ui.input).len(), 1);
    }

    #[test]
    fn adjacent_quoted_paths_support_independent_keyboard_editing() {
        let first = "\"/tmp/a.png\"";
        let second = "\"/tmp/b.png\"";
        let raw = format!("{first}{second}");
        for key in [
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        ] {
            let mut ui = sample();
            paste_text(&mut ui, &raw);
            press(&mut ui, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            assert_eq!(ui.cursor, first.chars().count());
            press(&mut ui, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
            assert_eq!(ui.cursor, raw.chars().count());
            press(&mut ui, key);
            assert_eq!(ui.input, first);
            assert_eq!(ui.cursor, first.chars().count());
        }
        let mut ui = sample();
        paste_text(&mut ui, &raw);
        ui.cursor = 0;
        press(&mut ui, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(ui.input, second);
        assert_eq!(ui.cursor, 0);
    }

    #[test]
    fn ordinary_paste_fragments_are_not_separated_or_rewritten() {
        for (first, second, expected) in [
            ("前", "后", "前后"),
            ("/tmp/", "a.png", "/tmp/a.png"),
            ("/tmp/a.png", "说明", "/tmp/a.png说明"),
            ("/tmp/a.png", ".backup.png", "/tmp/a.png.backup.png"),
            ("'/tmp/中文", " 名称.png'", "'/tmp/中文 名称.png'"),
        ] {
            let mut ui = sample();
            paste_text(&mut ui, first);
            paste_text(&mut ui, second);
            assert_eq!(ui.input, expected);
        }
    }

    #[test]
    fn path_labels_edit_atomically_and_word_delete_keeps_surrounding_text() {
        let mut ui = sample();
        paste_text(&mut ui, "前 '/tmp/中文 名称.png'");
        let end = ui.cursor;
        press(&mut ui, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(ui.cursor, 2);
        press(&mut ui, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(ui.cursor, end);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(ui.input, "前 ");
        assert_eq!(ui.cursor, 2);
        paste_text(&mut ui, "/tmp/a.png");
        press(
            &mut ui,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(ui.input, "前 ");
        paste_text(&mut ui, "/tmp/b.png");
        press(&mut ui, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        press(&mut ui, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(ui.input, "前 ");
    }

    #[test]
    fn original_path_and_clipboard_data_can_be_sent_together() {
        let mut ui = sample();
        let raw = "/tmp/中文 名称.png";
        paste_text(&mut ui, raw);
        apply_paste(&mut ui, Ok(clipboard::Content::Image(image())));
        let (tx, mut rx) = mpsc::channel(1);
        room_key(
            &mut ui,
            enter(),
            &mut Vec::new(),
            &mut None,
            Some(&tx),
            &mut None,
        );
        assert!(matches!(rx.try_recv().unwrap(),
            ClientMsg::Ask { text, images, .. } if text == raw && images == vec![image()]));
        assert!(ui.input.is_empty());
        assert!(ui.images.is_empty());
    }

    #[test]
    fn plain_enter_sends_text_with_inserted_newline() {
        let mut ui = sample();
        ui.input = "前后".into();
        ui.cursor = 1;
        let mut hist = InputHist::default();
        let (tx, mut rx) = mpsc::channel(4);
        for key in [KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), enter()] {
            assert!(!handle_key(
                &mut ui,
                Event::Key(key),
                &mut hist,
                Some(&tx),
                &mut None,
            ));
        }
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Say { text, .. } if text == "前\n后"
        ));
        assert_eq!(hist.items, vec!["前\n后"]);
        assert!(ui.input.is_empty());
        assert_eq!(ui.cursor, 0);
    }

    #[test]
    fn shift_enter_ignores_release_and_accepts_repeat() {
        let mut ui = sample();
        let mut hist = InputHist::default();
        for (kind, expected) in [
            (KeyEventKind::Release, ""),
            (KeyEventKind::Press, "\n"),
            (KeyEventKind::Repeat, "\n\n"),
        ] {
            handle_key(
                &mut ui,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Enter,
                    KeyModifiers::SHIFT,
                    kind,
                )),
                &mut hist,
                None,
                &mut None,
            );
            assert_eq!(ui.input, expected);
            assert_eq!(ui.cursor, expected.chars().count());
            assert!(hist.items.is_empty());
        }
    }

    #[test]
    fn image_only_paste_and_enter_sends_multiple_images_without_preview() {
        let mut ui = sample();
        for _ in 0..2 {
            apply_paste(&mut ui, Ok(clipboard::Content::Image(image())));
        }
        assert!(ui.input.is_empty());
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("[📷 clipboard-1.png]"), "{text}");
        assert!(text.contains("[📷 clipboard-2.png]"), "{text}");
        assert!(!text.contains(&image().data), "{text}");
        let (tx, mut rx) = mpsc::channel(4);
        let mut history = Vec::new();
        room_key(
            &mut ui,
            enter(),
            &mut history,
            &mut None,
            Some(&tx),
            &mut None,
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Ask { text, images, runner, to: None, .. }
            if text == "请识别图片内容" && images == vec![image(), image()] && runner.as_deref() == Some(RUMI))
        );
        assert!(ui.images.is_empty());
        assert!(ui.input.is_empty());
        assert_eq!(history, vec!["请识别图片内容"]);
    }

    #[test]
    fn image_routes_follow_mentions_and_dm_view() {
        for (text, dm, expected_to, expected_runner) in [
            ("说明这张图", false, None, Some(RUMI)),
            ("@copilot 看图", false, None, Some(RUMI)),
            ("@rumi-bot 看图", false, None, Some(RUMI)),
            ("@bob 看图", false, None, Some("bob")),
            ("@vision 看图", false, None, Some("vision")),
            ("@rumi", false, None, Some(RUMI)),
            ("看图", true, Some("bob"), None),
        ] {
            let mut ui = sample();
            ui.agents.push("vision".into());
            if dm {
                ui.view = View::Dm("bob".into());
            }
            ui.input = text.into();
            ui.cursor = ui.input.chars().count();
            ui.images.push(image());
            let (tx, mut rx) = mpsc::channel(4);
            submit_images(&mut ui, &mut Vec::new(), &mut None, Some(&tx));
            let ClientMsg::Ask {
                to,
                runner,
                images,
                text: sent,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected image request");
            };
            assert_eq!(to.as_deref(), expected_to, "{text}");
            assert_eq!(runner.as_deref(), expected_runner, "{text}");
            assert_eq!(images, vec![image()]);
            if text == "@rumi" {
                assert_eq!(sent, "@rumi 请识别图片内容");
            } else {
                assert_eq!(sent, text);
            }
        }
    }

    #[test]
    fn image_send_failures_preserve_draft() {
        for failure in ["offline", "full", "closed", "route", "command"] {
            let mut ui = sample();
            ui.input = match failure {
                "route" => "@nobody 看图",
                "command" => "/help",
                _ => "看图",
            }
            .into();
            ui.cursor = ui.input.chars().count();
            ui.images.push(image());
            let original = ui.input.clone();
            let (tx, mut rx) = mpsc::channel(1);
            if failure == "full" {
                tx.try_send(ClientMsg::Rename {
                    name: "test".into(),
                })
                .unwrap();
            } else if failure == "closed" {
                rx.close();
            }
            submit_images(
                &mut ui,
                &mut Vec::new(),
                &mut None,
                (failure != "offline").then_some(&tx),
            );
            assert_eq!(ui.input, original, "{failure}");
            assert_eq!(ui.images, vec![image()], "{failure}");
            assert!(!ui.toast.is_empty(), "{failure}");
        }
    }

    #[test]
    fn image_paste_failure_preserves_existing_images_and_empty_backspace_removes_one() {
        let mut ui = sample();
        ui.images.push(image());
        apply_paste(&mut ui, Err("无法读取剪贴板".into()));
        assert_eq!(ui.images, vec![image()]);
        assert_eq!(ui.toast, "无法读取剪贴板");
        apply_paste(
            &mut ui,
            Ok(clipboard::Content::Image(Image {
                data: "bad".into(),
                mime_type: "image/png".into(),
            })),
        );
        assert_eq!(ui.images, vec![image()]);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert!(ui.images.is_empty());
    }

    #[test]
    fn empty_paste_reads_clipboard_image_and_enter_sends_it() {
        let mut ui = sample();
        let note = input_note(Event::Paste(String::new()), || {
            Ok(clipboard::Content::Image(image()))
        });
        let Note::Clipboard(content) = note else {
            panic!("empty paste must read the system clipboard");
        };
        apply_paste(&mut ui, content);
        assert_eq!(ui.images, vec![image()]);
        assert!(ui.input.is_empty());

        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(frame_text(&term).contains("[📷 clipboard-1.png]"));

        let (tx, mut rx) = mpsc::channel(4);
        handle_key(
            &mut ui,
            Event::Key(enter()),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Ask { images, .. } if images == vec![image()]
        ));
        assert!(ui.images.is_empty());
    }

    #[test]
    fn empty_paste_clipboard_error_is_visible_and_preserves_draft() {
        let mut ui = sample();
        ui.input = "看图".into();
        ui.cursor = 2;
        ui.images.push(image());
        let Note::Clipboard(content) =
            input_note(Event::Paste(String::new()), || Err("无法读取剪贴板".into()))
        else {
            panic!("empty paste must read the system clipboard");
        };
        apply_paste(&mut ui, content);
        assert_eq!(ui.toast, "无法读取剪贴板");
        assert_eq!(ui.input, "看图");
        assert_eq!(ui.cursor, 2);
        assert_eq!(ui.images, vec![image()]);
    }

    #[test]
    fn nonempty_paste_keeps_event_text_without_reading_clipboard() {
        for text in ["普通文字", "第一行\r\n第二行", " ", "\n"] {
            let Note::Key(ev) = input_note(Event::Paste(text.into()), || {
                panic!("text paste must not read potentially unrelated clipboard images");
            }) else {
                panic!("nonempty paste must remain a text event");
            };
            assert_eq!(ev, Event::Paste(text.into()));
        }
    }

    #[test]
    fn paste_shortcuts_and_multiline_text_do_not_submit_messages() {
        assert!(is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL
        )));
        assert!(is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::SUPER
        )));
        assert!(!is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::NONE
        )));
        let mut ui = sample();
        ui.input = "前后".into();
        ui.cursor = 1;
        let (tx, mut rx) = mpsc::channel(4);
        handle_key(
            &mut ui,
            Event::Paste("第一行\r\n第二行".into()),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        );
        assert_eq!(ui.input, "前第一行\n第二行后");
        assert_eq!(ui.cursor, "前第一行\n第二行".chars().count());
        assert!(rx.try_recv().is_err());
        apply_paste(&mut ui, Ok(clipboard::Content::Text("文字".into())));
        assert_eq!(ui.input, "前第一行\n第二行文字后");
    }

    #[test]
    fn copy_shortcuts_accept_terminal_key_variants() {
        for modifiers in [KeyModifiers::SUPER, KeyModifiers::CONTROL] {
            assert!(is_copy_key(&KeyEvent::new(KeyCode::Char('c'), modifiers)));
            assert!(is_copy_key(&KeyEvent::new(KeyCode::Char('C'), modifiers)));
        }
        assert!(!is_copy_key(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE
        )));
    }

    #[test]
    fn click_name_fills_mention_and_keeps_the_cursor_after_it() {
        let mut ui = sample();
        ui.name_marks = vec![NameHit {
            x: 2,
            y: 1,
            w: 3,
            name: "bob".into(),
        }];
        click_name(&mut ui, 2, 1);
        assert_eq!(ui.input, "@bob ");
        assert_eq!(ui.cursor, ui.input.chars().count());

        ui.input = "你好".into();
        ui.cursor = 2;
        click_name(&mut ui, 4, 1);
        assert_eq!(ui.input, "你好 @bob ");
        assert_eq!(ui.cursor, ui.input.chars().count());

        let kept = ui.input.clone();
        click_name(&mut ui, 0, 0);
        assert_eq!(ui.input, kept);

        ui.input = "@b".into();
        ui.cursor = 2;
        click_name(&mut ui, 2, 1);
        assert_eq!(ui.input, "@bob ");
        assert_eq!(ui.cursor, 5);
    }

    #[test]
    fn ask_button_sends_the_error_to_rumi() {
        let mut ui = sample();
        ui.ask_marks = vec![AskHit {
            x: 4,
            y: 2,
            w: 2,
            text: "这个报错帮我看一下（bob）：\nerror: boom".into(),
        }];
        hand_error(&mut ui, None, 4, 2);
        assert_eq!(ui.toast, "还没连上，丢不出去");

        let (tx, mut rx) = mpsc::channel(1);
        hand_error(&mut ui, Some(&tx), 5, 2);
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
                assert!(text.contains("error: boom"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ui.toast, "已丢给 rumi");
        hand_error(&mut ui, Some(&tx), 1, 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn hint_is_dim_and_each_action_has_its_own_line() {
        let mut ui = sample();
        ui.toast = "已丢给 rumi".into();
        let line = super::status::hint(&ui, 48);
        assert_eq!(
            line.spans
                .iter()
                .find(|span| span.content.contains("已丢给 rumi"))
                .unwrap()
                .style
                .fg,
            Some(ui.palette.dim)
        );
        assert_ne!(ui.palette.dim, ui.palette.gold);
        assert!(line
            .spans
            .iter()
            .all(|s| s.style.fg != Some(ui.palette.gold)));

        press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert!(ui.toast.is_empty(), "typing clears the previous hint");
        ui.input.clear();
        ui.cursor = 0;

        ui.view = View::Dm("bob".into());
        let dm = hint_text(&ui);
        assert!(dm.contains("私信 · bob"), "{dm}");
        assert!(!dm.contains("g 待决"), "{dm}");
        assert!(super::status::hint(&ui, 80).to_string().contains("/ 命令"));
        assert!(!dm.contains("已丢给"), "{dm}");

        ui.view = View::Room;
        ui.busy = true;
        let again = hint_text(&ui);
        assert!(again.contains("重连中"), "{again}");
        assert!(!again.contains("命令"), "{again}");

        ui.name.clear();
        let boot = hint_text(&ui);
        assert!(boot.contains("连接中"), "{boot}");
        assert!(!boot.contains("重连中"), "{boot}");

        ui.busy = false;
        ui.name = "ada".into();
        ui.queued = 2;
        let queued = super::status::hint(&ui, 48);
        let queued_text = hint_text(&ui);
        assert!(queued_text.contains("排队 2"), "{queued_text}");
        assert!(queued
            .spans
            .iter()
            .all(|s| s.style.fg != Some(ui.palette.gold)));

        let mut inflight = None;
        room_key(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut Vec::new(),
            &mut None,
            None,
            &mut inflight,
        );
        assert_eq!(ui.toast, "Esc 已停");
        handle_cmd(&mut ui, "/stop", None, &mut inflight);
        assert_eq!(ui.toast, "/stop 已停");
        ui.queued = 1;
        let quit = handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut InputHist::default(),
            None,
            &mut inflight,
        );
        assert!(!quit);
        assert_eq!(ui.toast, "Ctrl-C 已停");

        ui.toast = "Ctrl-C 已停".into();
        handle_key(
            &mut ui,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut InputHist::default(),
            None,
            &mut inflight,
        );
        assert!(ui.toast.is_empty(), "scroll clears the previous hint");
    }

    #[test]
    fn reply_icon_quotes_into_the_composer() {
        let mut ui = sample();
        ui.reply_marks = vec![ReplyHit {
            x: 4,
            y: 2,
            w: 2,
            text: "↩ bob：登录态用什么存".into(),
        }];
        click_reply(&mut ui, 4, 2);
        assert_eq!(ui.input, "↩ bob：登录态用什么存\n");
        assert_eq!(ui.cursor, ui.input.chars().count());
        assert_eq!(ui.toast, "在回这句");

        ui.input.push_str("接着说");
        ui.cursor = ui.input.chars().count();
        ui.reply_marks[0].text = "↩ alice：另一句".into();
        click_reply(&mut ui, 5, 2);
        assert_eq!(ui.input, "↩ alice：另一句\n接着说");
        assert_eq!(ui.cursor, ui.input.chars().count());

        let kept = ui.input.clone();
        assert!(!click_reply(&mut ui, 0, 0));
        assert_eq!(ui.input, kept);
    }

    #[test]
    fn wheel_scrolls_inside_the_room() {
        let mut ui = sample();
        assert!(ui.follow);
        wheel(&mut ui, MouseEventKind::ScrollUp);
        assert!(!ui.follow);
        assert_eq!(ui.scroll, WHEEL);
        wheel(&mut ui, MouseEventKind::ScrollDown);
        assert_eq!(ui.scroll, 0);
        assert!(ui.follow);
    }
}
