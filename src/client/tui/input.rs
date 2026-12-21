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
    // 粘的整段就是一个附件（文件路径 / file:// / 裸链接）：让它独占一行，
    // 已经输入的字原样留在上下行，绝不被 token 粘连后当成附件名吞掉。
    if attachments::attachment_like(&text) {
        insert_own_line(ui, text.trim());
        return;
    }
    let at = byte_at(&ui.input, ui.cursor);
    let count = text.chars().count();
    let pasted = attachments::tags(&text);
    let leading = attachments::starts_with_tag_path(&text)
        && ui.input[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace());
    let trailing = pasted.last().is_some_and(|tag| {
        tag.range.end == count
            && attachments::starts_with_tag_path(&text[byte_at(&text, tag.range.start)..])
    }) && ui.input[at..]
        .chars()
        .next()
        .is_some_and(|ch| !ch.is_whitespace());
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
    match content {
        Ok(clipboard::Content::Text(text)) => paste_text(ui, &text),
        Ok(clipboard::Content::Png(png)) => attach_image(ui, png),
        Err(e) => ui.toast = e,
    }
}

/// 剪贴板里的截图：落成临时文件，光标处插入临时文件路径当正文 token。
/// 输入框里它就是一段带 [📷 名] 标签的文字，整块退格可删；Enter 时按路径读回图发送。
fn attach_image(ui: &mut UiState, png: Vec<u8>) {
    reset_hint(ui);
    // 非法或超限的图当场拒收：不留占位，也不写临时文件。
    if let Err(e) = Image::from_png(&png) {
        ui.toast = e;
        return;
    }
    let path = match clipboard::save(&ui.clipboard_dir, &png) {
        Ok(path) => path,
        Err(e) => {
            ui.toast = e;
            return;
        }
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    insert_own_line(ui, &path.to_string_lossy());
    ui.toast = format!("已粘贴截图 {name}，Enter 发送");
}

/// 光标处插入一段附件 token（文件路径 / 链接）：它独占一行，不在已输入的字上搭便车。
/// 光标所在行有正文就在它前面换行，后面有正文就在它后面换行；整行只有它时补一个后置空格
/// （跟以前一样方便接着打字）。光标停在 token 末尾或后面新起的那行开头，一次退格整块吃掉。
pub(super) fn insert_own_line(ui: &mut UiState, token: &str) {
    let at = byte_at(&ui.input, ui.cursor);
    let line_before: String = ui.input[..at].chars().rev().take_while(|ch| *ch != '\n').collect();
    let line_after: String = ui.input[at..].chars().take_while(|ch| *ch != '\n').collect();
    let mut inserted = String::new();
    if line_before.chars().any(|ch| !ch.is_whitespace()) {
        inserted.push('\n');
    }
    let lead = inserted.chars().count();
    inserted.push_str(token);
    let mut back = 0;
    if line_after.chars().any(|ch| !ch.is_whitespace()) {
        inserted.push('\n');
        back = 1;
    } else if line_after.is_empty() && at == ui.input.len() {
        inserted.push(' ');
    }
    ui.input.insert_str(at, &inserted);
    ui.cursor += lead + token.chars().count() + back;
    ui.cursor = attachments::snap_cursor(&ui.input, ui.cursor);
    ui.comp_key.clear();
}

/// 输入框里的截图占位 token（指向临时剪贴板目录的图片路径）。
pub(super) fn clipboard_placeholders(ui: &UiState) -> bool {
    !attachments::clipboard_tags(&ui.input, &ui.clipboard_dir).is_empty()
}

/// 发送前把输入框里的截图占位读回图片，并从正文里剔除这些路径。
/// 挂着的 `ui.images`（重放的含图消息）一并带上；文件读不到或超协议上限就整条拒发，
/// 输入框原样不动，不留半成品消息。
fn collect_images(ui: &UiState) -> Result<(Vec<Image>, String), String> {
    let chars: Vec<char> = ui.input.chars().collect();
    let tags = attachments::clipboard_tags(&ui.input, &ui.clipboard_dir);
    let mut images = ui.images.clone();
    let mut text = String::new();
    let mut raw = 0;
    for tag in &tags {
        text.extend(&chars[raw..tag.range.start]);
        raw = tag.range.end;
        let path: String = chars[tag.range.clone()].iter().collect();
        let path = path.trim_matches(|ch| ch == '\'' || ch == '"');
        let bytes = std::fs::read(path).map_err(|e| format!("截图文件读不到: {e}"))?;
        images.push(Image::from_png(&bytes)?);
    }
    text.extend(&chars[raw..]);
    if !tags.is_empty() {
        rumi_core::protocol::validate_images(&images)?;
        text = tidy_text(&text);
    }
    Ok((images, text))
}

/// 剔占位路径后的文本收拾：每行压缩连续空白、去掉空行（独占一行的附件被删后不留空行），
/// 免得占位被删掉后留一串空格，或者发出首尾带空的正文。
fn tidy_text(text: &str) -> String {
    text.split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
    let (images, body) = match collect_images(ui) {
        Ok(found) => found,
        Err(e) => {
            ui.toast = e;
            return false;
        }
    };
    let raw = body.trim().to_string();
    if raw.starts_with('/') && !attachments::starts_with_tag(&raw) {
        ui.toast = "图片不能随斜杠命令发送；删掉开头的 / 再发".into();
        return false;
    }
    let raw = super::detail::carry_note(ui, &raw);
    let mention_empty =
        find_mention(ui, &raw).is_some_and(|hit| mention_body(&raw, hit.start, hit.end).is_empty());
    let segments = super::outbound::ask_segments(&raw, mention_empty);
    let payload = super::outbound::Payload::from_segments(segments.clone());
    if let Err(receipt) = payload.check(&segments) {
        super::outbound::reject(ui, &raw, &receipt);
        return false;
    }
    let text = payload.wire;
    let runner = match agent_route(ui, &text) {
        Some(AgentRoute::Bad(e)) => {
            ui.toast = e;
            return false;
        }
        Some(AgentRoute::Executor(executor)) => Some(executor),
        Some(AgentRoute::Rumi) | None => Some(RUMI.into()),
    };
    let id = super::activity::message_id(ui);
    let msg = ClientMsg::Ask {
        text: text.clone(),
        to: None,
        runner,
        images: images.clone(),
        id: id.clone(),
    };
    if let Err(e) = rumi_core::wire::frame_of(&msg) {
        ui.toast = format!("图片消息无法发送: {e}");
        return false;
    }
    if let Err(e) = tx.try_send(msg.clone()) {
        ui.toast = format!("图片消息未发送: {e}");
        return false;
    }
    history.push(text.clone());
    *hist_pos = None;
    super::commands::track_chat(ui, &text, id, msg, segments, None);
    ui.input.clear();
    ui.images.clear();
    ui.cursor = 0;
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = format!("已发送 {} 张图片，等待 Hub 确认", images.len());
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
        Event::Key(key) if key.kind == KeyEventKind::Release => false,
        Event::Key(key) if key.kind != KeyEventKind::Release => {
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
            )
        }
        Event::Mouse(mouse) => {
            // Shift+左键拖选留给终端原生选择（多数终端按住 Shift 绕过鼠标上报）。
            if mouse.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(
                    mouse.kind,
                    MouseEventKind::Down(MouseButton::Left)
                        | MouseEventKind::Drag(MouseButton::Left)
                        | MouseEventKind::Up(MouseButton::Left)
                )
            {
                return false;
            }
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    // 按下时定归属：落进详情正文走详情选区，落进对话区走对话选区，
                    // 两区互不干扰；落在空白处则清掉两边的选区。
                    if super::detail::in_text(ui, mouse.column, mouse.row) {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                        ui.detail.selection_anchor = Some((mouse.column, mouse.row));
                        ui.detail.selection_end = ui.detail.selection_anchor;
                    } else if frame::in_transcript(ui, mouse.column, mouse.row) {
                        super::detail::drop_selection(ui);
                        ui.selection_anchor = Some((mouse.column, mouse.row));
                        ui.selection_end = ui.selection_anchor;
                    } else {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                        super::detail::drop_selection(ui);
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    // 拖选终点收敛在按下时归属的那一区内，选区不跨区。
                    if ui.detail.selection_anchor.is_some() {
                        ui.detail.selection_end =
                            Some(super::detail::clamp_to_text(ui, mouse.column, mouse.row));
                    } else if ui.selection_anchor.is_some() {
                        ui.selection_end = Some(clamp_to_transcript(ui, mouse.column, mouse.row));
                    }
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let in_detail = ui.detail.selection_anchor.is_some();
                    let (anchor, end) = if in_detail {
                        (
                            ui.detail.selection_anchor,
                            ui.detail.selection_end.or(ui.detail.selection_anchor),
                        )
                    } else {
                        (ui.selection_anchor, ui.selection_end.or(ui.selection_anchor))
                    };
                    let moved = anchor.is_some() && anchor != end;
                    // 按下与抬起落在详情里同一个链接上时算点击，即使指针有一两列抖动；
                    // 表格单元格里的链接同样按命中区判定。
                    let link_click = match anchor {
                        Some(a) if in_detail => {
                            super::detail::click_link(ui, a.0, a.1).filter(|pressed| {
                                super::detail::click_link(ui, mouse.column, mouse.row)
                                    .is_some_and(|released| &released == pressed)
                            })
                        }
                        _ => None,
                    };
                    if let Some(link) = link_click {
                        super::detail::drop_selection(ui);
                        follow_detail_link(ui, net_tx, &link);
                        return false;
                    }
                    if !moved {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                        super::detail::drop_selection(ui);
                    } else if in_detail {
                        if let Some(text) = super::detail::selected_text(ui) {
                            copy_text(ui, text, "已复制选中文案");
                        }
                    } else if let Some((start, stop)) = anchor.zip(end) {
                        if let Some(text) = frame::selected_text(ui, start, stop)
                            .filter(|text| !text.is_empty())
                        {
                            copy_text(ui, text, "已复制选中文案");
                        }
                    }
                    if !moved && click_status(ui, mouse.column, mouse.row) {
                        return false;
                    }
                    if !moved
                        && ui.detail.is_open()
                        && ui.detail.area.contains((mouse.column, mouse.row).into())
                    {
                        if !super::detail::click_action(ui, net_tx, mouse.column, mouse.row) {
                            click_detail_link(ui, net_tx, mouse.column, mouse.row);
                        }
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
                _ => wheel(ui, mouse.column, mouse.row, mouse.kind),
            }
            false
        }
        Event::Resize(_, _) => false,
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

/// 把拖选终点收敛进对话区：越出对话区的坐标不并入选区。
fn clamp_to_transcript(ui: &UiState, x: u16, y: u16) -> (u16, u16) {
    let (ox, oy) = ui.transcript_origin;
    let (width, height) = ui.transcript_size;
    if width == 0 || height == 0 {
        return (x, y);
    }
    (
        x.clamp(ox, ox.saturating_add(width)),
        y.clamp(oy, oy.saturating_add(height - 1)),
    )
}

/// Ctrl+C 的复制内容：先取对话区选区，没有再取详情面板选区；两区选区各自独立。
fn selected_chat_text(ui: &UiState) -> Option<String> {
    if let Some((start, end)) = ui.selection_anchor.zip(ui.selection_end) {
        if start != end {
            if let Some(text) = frame::selected_text(ui, start, end).filter(|t| !t.is_empty()) {
                return Some(text);
            }
        }
    }
    super::detail::selected_text(ui).filter(|text| !text.is_empty())
}

fn copy_chat(ui: &mut UiState, copy: impl FnOnce(&mut UiState, String, &str)) -> bool {
    if let Some(text) = selected_chat_text(ui) {
        copy(ui, text, "已复制选中文案");
        return true;
    }
    if !ui.input.is_empty() {
        copy(ui, ui.input.clone(), "已复制输入内容");
    }
    true
}

pub(super) fn copy_text(ui: &mut UiState, text: String, success: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => ui.toast = success.into(),
        Err(e) => ui.toast = format!("复制失败: {e}"),
    }
}

fn submit_setup(ui: &mut UiState) -> bool {
    let answer = ui.input.trim().to_string();
    ui.input.clear();
    ui.cursor = 0;
    ui.comp_key.clear();
    ui.comp_i = 0;
    let data = crate::data_dir_or_default();
    let outcome = {
        let Some(wizard) = ui.setup.as_mut() else {
            return false;
        };
        wizard.accept(&data, &answer)
    };
    match outcome {
        Ok(crate::onboarding::WizardReply::Next) => {
            if let Some(question) = ui.setup.as_ref().map(|wizard| wizard.question()) {
                ui.bubbles.push(super::reconnect::sys_bubble(question));
            }
            ui.toast = "继续按提示输入后回车".into();
        }
        Ok(crate::onboarding::WizardReply::Done(notes)) => {
            ui.setup = None;
            ui.auto_reload = true;
            for note in notes {
                ui.bubbles.push(super::reconnect::sys_bubble(note));
            }
            ui.toast = "模型后端配置完成，准备自动重载".into();
        }
        Err(message) => ui.toast = message,
    }
    false
}

fn room_key_tracked(
    ui: &mut UiState,
    key: KeyEvent,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    if super::detail::key(ui, &key, net_tx, copy_text) {
        return false;
    }

    reset_hint(ui);
    if notice_key_event(ui, &key) {
        return false;
    }
    match key.code {
        // Shift+Enter 与 Alt+Enter 都只插换行、不提交。
        // Apple Terminal（TERM_PROGRAM=Apple_Terminal）不支持 kitty 键盘协议，
        // 实测它把 Shift+Enter 上报成 ESC CR（1b 0d），crossterm 把它解成 Alt+Enter；
        // 不接 ALT 这一手，Shift+Enter 在这类终端上就落到下面的 Enter 分支直接提交。
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
        {
            paste_text(ui, "\n");
            *hist_pos = None;
        }
        // 原始模式下终端把 Shift+Enter 上报成 LF（0x0A）时，crossterm 把它解成 Ctrl+J；
        // 不接这一手的话，这类终端上 Shift+Enter 既不换行也不提交，按键直接被吞掉。
        KeyCode::Char('j' | 'J') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            paste_text(ui, "\n");
            *hist_pos = None;
        }
        KeyCode::Enter => {
            if ui.setup.is_some() {
                return submit_setup(ui);
            }
            // 含图发送：重放挂着的 ui.images，或输入框里有粘贴截图落成的路径占位。
            if !ui.images.is_empty() || clipboard_placeholders(ui) {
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
                && (!pending.starts_with('/') || attachments::starts_with_tag(pending))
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

/// 点底栏「在做 N」「异常 M」：在右侧详情面板直接打开在途任务清单。
pub(super) fn click_status(ui: &mut UiState, col: u16, row: u16) -> bool {
    let Some(kind) = ui
        .status_marks
        .iter()
        .find(|hit| row == hit.y && col >= hit.x && col < hit.x.saturating_add(hit.w))
        .map(|hit| hit.kind)
    else {
        return false;
    };
    super::detail::open_active_tasks(ui, kind);
    true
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

/// 点聊天正文里的可点词条：网址外部打开；笔记/定时任务/任务词条在右侧展开详情。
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
    follow_link(ui, net_tx, &link);
    true
}

/// 点详情面板正文里的可点链接：内部对象在面板内跳转并压入历史栈，外部网址交浏览器。
pub(super) fn click_detail_link(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    col: u16,
    row: u16,
) -> bool {
    let Some(link) = super::detail::click_link(ui, col, row) else {
        return false;
    };
    follow_detail_link(ui, net_tx, &link);
    true
}

fn follow_detail_link(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &crate::presentation::links::DictLink,
) {
    use crate::presentation::links::LinkKind;
    match &link.kind {
        LinkKind::Note => super::detail::navigate_note(ui, link.target.trim()),
        LinkKind::Cron => super::detail::navigate_cron(ui, link.target.trim(), net),
        LinkKind::Task => super::detail::navigate_task(ui, link.target.trim(), net),
        _ => follow_link(ui, net, link),
    }
}

fn follow_link(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &crate::presentation::links::DictLink,
) {
    use crate::presentation::links::LinkKind;
    match &link.kind {
        LinkKind::Url => {
            ui.toast = match super::term_links::open_in_browser(&link.target) {
                Ok(()) => format!("已打开 {}", link.target),
                Err(error) => error,
            };
        }
        LinkKind::External => {
            ui.toast = match super::term_links::open_registered_link(&link.target) {
                Ok(()) => format!("已打开 {}", link.target),
                Err(error) => error,
            };
        }
        LinkKind::Cmd => ui.toast = format!("命令未执行：{}", link.target),
        LinkKind::ExecutorActionConfirm => {
            let sent = net.is_some_and(|net| {
                net.try_send(ClientMsg::ExecutorActionConfirm {
                    confirmation_id: link.target.clone(),
                })
                .is_ok()
            });
            ui.toast = if sent {
                "已提交确认，等待执行回执".into()
            } else {
                "确认未提交（未连接或队列已满）".into()
            };
        }
        LinkKind::Note => {
            super::detail::open_note(ui, link.target.trim());
        }
        LinkKind::Cron => {
            super::detail::open_cron(ui, link.target.trim(), net);
        }
        // 任务词条：打开右侧详情；对话流里有对应通知时仍顺手就地展开。
        LinkKind::Task => {
            let target = link.target.trim();
            super::detail::open_task(ui, target, net);
            let index = super::progress::TaskIndex::new(ui);
            let key = ui
                .bubbles
                .iter()
                .filter(|bubble| super::transcript::is_notice(ui, &index, bubble))
                .find(|bubble| super::transcript::notice_card(&index, bubble) == target)
                .map(|bubble| super::transcript::notice_key(&index, bubble));
            if let Some(key) = key {
                ui.notice_open.insert(key);
                ui.notice_focus = Some(key);
            }
        }
        LinkKind::Other(kind) => ui.toast = format!("不支持的链接类型：{kind}"),
    }
}

/// 折叠通知的键位：^o 一键展开/折回全部。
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
    if super::mentions::executor_names(ui).contains(&name) {
        insert_mention(ui, &name);
    }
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
    // 打字不粘在附件 token 上：贴着 token 边界敲非空白字时先自动隔一个空格。
    // 不然 `…/a.png你好` 会认不出标签：标签吞掉正文，截图也不再随消息发送。
    if !ch.is_whitespace() && attachments::glued_at(s, *cursor) {
        let at = byte_at(s, *cursor);
        s.insert(at, ' ');
        *cursor += 1;
    }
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

pub(super) fn wheel(ui: &mut UiState, col: u16, row: u16, kind: MouseEventKind) {
    if super::detail::wheel(ui, col, row, kind) {
        return;
    }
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

/// 本机 macOS 的 Cmd+V 自检状态。Apple Terminal 遇到「剪贴板只有图片」时把 Cmd+V 吞了，
/// 键盘线程在每轮询超时时看一次 HID 的 V 键：只在按下沿、带 Cmd、剪贴板没有文字、
/// 且这次按下还没被 crossterm 的粘贴事件接管时，当成一次粘贴。
#[derive(Default)]
pub(super) struct LocalPaste {
    held: bool,
    consumed: bool,
}

impl LocalPaste {
    /// crossterm 已经送来了这次按下的粘贴（iTerm/kitty 的 Cmd+V 事件或 Terminal 的 Paste 事件）：
    /// 本次按下不再自检，避开一次按键贴两遍。
    pub(super) fn note_event_paste(&mut self) {
        self.consumed = true;
    }

    /// 纯判定：v_down 是 HID 里 V 键此刻的状态。按住不放只触发一次，松开后才重新计数。
    /// `frontmost_ok` / `has_text` 只在真到要贴时才求值（每次按下至多一次）。
    pub(super) fn step(
        &mut self,
        v_down: bool,
        cmd_down: bool,
        frontmost_ok: impl FnOnce() -> bool,
        has_text: impl FnOnce() -> bool,
    ) -> bool {
        if !v_down {
            self.held = false;
            self.consumed = false;
            return false;
        }
        if self.held {
            return false;
        }
        self.held = true;
        if !cmd_down || self.consumed || !frontmost_ok() || has_text() {
            return false;
        }
        true
    }
}

pub(super) fn spawn_keys(tx: mpsc::UnboundedSender<Note>) -> std::thread::JoinHandle<()> {
    let local_paste = super::terminal::local_paste_enabled();
    let mut check = LocalPaste::default();
    // 本机自检要抓住一次快速的 Cmd+V 点按（按下到松开常常不足 200ms），采样周期缩到 40ms；
    // poll 有事件立刻返回，这只影响空闲唤醒频率，不增按键时延。
    let poll_wait = if local_paste {
        Duration::from_millis(40)
    } else {
        Duration::from_millis(200)
    };
    std::thread::spawn(move || loop {
        match crossterm::event::poll(poll_wait) {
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
                    // 终端自己把这次 Cmd+V 送进来了（iTerm/kitty 的粘贴键或 Terminal 的文字粘贴）：
                    // 本次按下的自检让开。修饰符已在上边补过，这里判到的就是最终形态。
                    if matches!(&ev, Event::Paste(_))
                        || matches!(&ev, Event::Key(key) if is_paste_key(key))
                    {
                        check.note_event_paste();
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
                // 只在轮询超时（没事件可读）时查，不抢 crossterm 事件、不增按键时延。
                if local_paste
                    && check.step(
                        super::terminal::v_key_down(),
                        super::terminal::command_down(),
                        super::terminal::frontmost_terminal,
                        clipboard::has_text,
                    )
                    && tx.send(Note::Clipboard(clipboard::read())).is_err()
                {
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
    fn plain_letters_reach_composer_and_ctrl_r_is_inert() {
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
            ui.input.clone()
        };
        assert_eq!(press(KeyCode::Char('m'), KeyModifiers::NONE), "m");
        assert_eq!(press(KeyCode::Char('r'), KeyModifiers::NONE), "mr");
        assert_eq!(press(KeyCode::F(6), KeyModifiers::NONE), "mr");
        // 琢磨已退役：Ctrl-R 不再打开任何面板，也不吞输入。
        assert_eq!(press(KeyCode::Char('r'), KeyModifiers::CONTROL), "mr");
    }

    #[test]
    fn enter_sends_chat_and_tab_does_not_refresh_panels() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "hello".into();
        ui.cursor = 5;
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        for code in [KeyCode::Enter, KeyCode::Tab, KeyCode::BackTab] {
            assert!(!room_key_tracked(
                &mut ui,
                KeyEvent::new(code, KeyModifiers::NONE),
                &mut history,
                &mut hist_pos,
                Some(&tx),
                &mut inflight,
            ));
        }
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Say { .. })));
        // 面板已退役：Tab/BackTab 只做补全导航，不再拉任务/定时/删除清单。
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn duplicate_stop_notice_is_collapsed() {
        let mut ui = bare("tester");
        for ts in [100, 101] {
            super::super::net_apply::apply_server(
                &mut ui,
                ServerMsg::Sys {
                    text: "job j1 已停止".into(),
                    ts,
                    tag: String::new(),
                    task_id: String::new(),
                },
            );
        }
        assert_eq!(
            ui.bubbles
                .iter()
                .filter(|b| b.kind == Kind::Sys && b.text == "job j1 已停止")
                .count(),
            1
        );
    }

    #[test]
    fn task_refresh_uses_compression_only_after_hub_negotiates_it() {
        let mut ui = bare("tester");
        assert!(matches!(
            super::super::net_apply::tasks_request(&ui),
            ClientMsg::Tasks
        ));
        ui.packed_tasks = true;
        assert!(matches!(
            super::super::net_apply::tasks_request(&ui),
            ClientMsg::TasksPacked
        ));
    }

    #[test]
    fn chat_allows_char_input() {
        let mut ui = bare("tester");
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;

        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            None,
            &mut inflight,
        );

        assert!(!quit);
        assert_eq!(ui.input, "a");
        assert_eq!(ui.cursor, 1);
    }

    #[test]
    fn local_cmd_v_check_fires_once_per_press_and_skips_text() {
        // 默认在终端前台：另开一个变量模拟「在别的 App 里按 Cmd+V」。
        let step = |check: &mut LocalPaste, v_down, cmd_down, has_text| {
            check.step(v_down, cmd_down, || true, || has_text)
        };

        // 按下沿 + Cmd + 剪贴板只有图：算一次粘贴。
        let mut check = LocalPaste::default();
        assert!(step(&mut check, true, true, false));
        // 按住不放：后续轮询不再触发，也不再去查前台 App 和剪贴板。
        assert!(!check.step(
            true,
            true,
            || panic!("按住时不该再查"),
            || panic!("按住时不该再查")
        ));
        // 松开后重新计数，下一次按下又能贴。
        assert!(!step(&mut check, false, true, false));
        assert!(step(&mut check, true, true, false));

        // 剪贴板有文字：一律不接管，让 Terminal 原生粘贴走 Event::Paste。
        let mut check = LocalPaste::default();
        assert!(!step(&mut check, true, true, true));
        // 同一次按下里剪贴板变成无文字也不补贴：这次按下已经交给 Terminal。
        assert!(!step(&mut check, true, true, false));

        // 没带 Cmd 的 V 只是打字；同一次按下里后加 Cmd 也不触发。
        let mut check = LocalPaste::default();
        assert!(!step(&mut check, true, false, false));
        assert!(!step(&mut check, true, true, false));
        assert!(!step(&mut check, false, false, false));
        assert!(step(&mut check, true, true, false));

        // 前台不是终端（在浏览器/聊天里按 Cmd+V）：不往 rumi 输入框贴图。
        let mut check = LocalPaste::default();
        assert!(!check.step(true, true, || false, || panic!("前台不是终端时不该再查剪贴板")));

        // crossterm 已送来这次按下的粘贴（iTerm/kitty 的 Cmd+V 事件）：自检让开，不双触发。
        let mut check = LocalPaste::default();
        check.note_event_paste();
        assert!(!step(&mut check, true, true, false));
        // 松开后清零，下一次按下照常自检。
        assert!(!step(&mut check, false, false, false));
        assert!(step(&mut check, true, true, false));
    }

    /// 剪贴板截图：1x1 PNG，颜色拿来区分两张图。
    fn screenshot(pixel: [u8; 4]) -> Vec<u8> {
        let image = arboard::ImageData {
            width: 1,
            height: 1,
            bytes: std::borrow::Cow::Borrowed(&pixel),
        };
        super::super::clipboard::encode_png(&image).unwrap()
    }

    /// 单测的截图临时目录：真临时目录 + 进程号去重，不碰 `~/.rumi`。
    fn clipboard_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-tui-clip-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 往输入框粘贴一张截图，返回落盘的临时路径（多张时取最后一个）。
    fn paste_screenshot(ui: &mut UiState, pixel: [u8; 4]) -> String {
        apply_paste(ui, Ok(clipboard::Content::Png(screenshot(pixel))));
        ui.input
            .split_whitespace()
            .filter(|token| token.contains("clipboard-"))
            .last()
            .unwrap_or_default()
            .to_string()
    }

    /// 输入框里看到的文字（行内 span 拼回去，字符级着色会把标签拆碎）。
    fn composer_text(ui: &UiState) -> Vec<String> {
        composer::lines(ui, 80)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn pasted_screenshot_lands_in_the_input_as_a_path_placeholder() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("placeholder");
        ui.clipboard_dir = dir.clone();

        let path = paste_screenshot(&mut ui, [255, 0, 0, 255]);

        // 图落成递增编号的临时文件，输入框里是它的路径。
        assert_eq!(PathBuf::from(&path), dir.join("clipboard-1.png"));
        assert_eq!(std::fs::read(&path).unwrap(), screenshot([255, 0, 0, 255]));
        assert_eq!(ui.input, format!("{path} "));
        // 光标停在 token 后，可以接着打字的位置是 token 末尾。
        assert_eq!(ui.cursor, path.chars().count());
        // 粘贴的图不再往 ui.images 塞。
        assert!(ui.images.is_empty());
        assert!(ui.toast.contains("clipboard-1.png"));
        // 输入框里就显示成 [📷 clipboard-1.png]，不是另起一行的图片行。
        let lines = composer_text(&ui);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("[📷 clipboard-1.png]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_pasted_screenshots_take_two_placeholders() {
        let mut ui = bare("tester");
        let dir = clipboard_dir("two");
        ui.clipboard_dir = dir.clone();

        let first = paste_screenshot(&mut ui, [255, 0, 0, 255]);
        ui.cursor = ui.input.chars().count();
        let second = paste_screenshot(&mut ui, [0, 255, 0, 255]);

        assert_eq!(first, dir.join("clipboard-1.png").to_string_lossy());
        assert_eq!(second, dir.join("clipboard-2.png").to_string_lossy());
        assert_eq!(ui.images.len(), 0);
        assert_eq!(ui.input.matches("clipboard-").count(), 2);
        // 两张图各自独立，后一张不覆盖前一张。
        assert_eq!(std::fs::read(&first).unwrap(), screenshot([255, 0, 0, 255]));
        assert_eq!(
            std::fs::read(&second).unwrap(),
            screenshot([0, 255, 0, 255])
        );
        let shown = composer_text(&ui).join("");
        assert!(shown.contains("[📷 clipboard-1.png]"));
        assert!(shown.contains("[📷 clipboard-2.png]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backspace_eats_the_whole_placeholder_at_once() {
        let mut ui = bare("tester");
        let dir = clipboard_dir("erase");
        ui.clipboard_dir = dir.clone();
        paste_screenshot(&mut ui, [255, 0, 0, 255]);
        let mut history = InputHist::default();
        let mut inflight = None;

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            &mut history,
            None,
            &mut inflight,
        ));

        assert!(!ui.input.contains("clipboard-1.png"));
        assert!(ui.input.trim().is_empty());
        assert_eq!(ui.cursor, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn placeholder_is_sent_as_an_image_and_dropped_from_the_text() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("send");
        ui.clipboard_dir = dir.clone();
        ui.input = "看看这个".into();
        ui.cursor = ui.input.chars().count();
        paste_screenshot(&mut ui, [255, 0, 0, 255]);
        assert!(ui.input.contains("clipboard-1.png"));
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));

        let sent = rx.try_recv().expect("含占位的输入要发出去");
        let ClientMsg::Ask { text, images, .. } = &sent else {
            panic!("应该发 Ask，实际 {sent:?}");
        };
        assert_eq!(text, "看看这个");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, Image::from_png(&screenshot([255, 0, 0, 255])).unwrap().data);
        assert!(ui.input.is_empty());
        assert!(ui.toast.contains("1 张图片"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn placeholder_in_the_middle_of_the_text_leaves_clean_spacing() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("middle");
        ui.clipboard_dir = dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clipboard-1.png");
        std::fs::write(&path, screenshot([9, 9, 9, 255])).unwrap();
        ui.input = format!("开头 {} 结尾", path.to_string_lossy());
        ui.cursor = ui.input.chars().count();
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));

        let ClientMsg::Ask { text, images, .. } = rx.try_recv().unwrap() else {
            panic!("应该发含图 Ask");
        };
        assert_eq!(text, "开头 结尾");
        assert_eq!(images.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pasted_screenshot_after_typed_text_takes_its_own_line() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("own-line");
        ui.clipboard_dir = dir.clone();
        ui.input = "看看这个".into();
        ui.cursor = ui.input.chars().count();

        let path = paste_screenshot(&mut ui, [3, 3, 3, 255]);

        // 已输入的字原样在，截图占位另起一行。
        assert_eq!(ui.input, format!("看看这个\n{path} "));
        let lines = composer_text(&ui);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].trim_start_matches("❯ "), "看看这个");
        assert!(lines[1].contains("[📷 clipboard-1.png]"));

        // 发出去：正文只剩原文，图照样带上。
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);
        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));
        let ClientMsg::Ask { text, images, .. } = rx.try_recv().expect("要发出去") else {
            panic!("应该发含图 Ask");
        };
        assert_eq!(text, "看看这个");
        assert_eq!(images.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pasted_attachment_in_the_middle_keeps_text_on_both_sides() {
        let mut ui = bare("tester");
        let dir = clipboard_dir("mid-line");
        ui.clipboard_dir = dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clipboard-1.png");
        std::fs::write(&path, screenshot([5, 5, 5, 255])).unwrap();
        ui.input = "开头结尾".into();
        ui.cursor = 2;

        apply_paste(&mut ui, Ok(clipboard::Content::Text(path.to_string_lossy().into())));

        assert_eq!(ui.input, format!("开头\n{}\n结尾", path.to_string_lossy()));
        let lines = composer_text(&ui);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].trim_start_matches("❯ "), "开头");
        assert!(lines[1].contains("[📷 clipboard-1.png]"));
        assert_eq!(lines[2].trim(), "结尾");
        // 光标落在后面那个正文行的开头，接着打字不粘路径。
        assert_eq!(ui.cursor, format!("开头\n{}\n", path.to_string_lossy()).chars().count());

        // 退格吃掉两个正文之间的那个换行：换成一个空格，不让路径把正文吃进去。
        let mut cursor = ui.cursor;
        attachments::erase(&mut ui.input, &mut cursor, false);
        let shown = composer_text(&ui).join("|");
        assert!(shown.contains("结尾"), "正文不能被标签吞掉: {shown}");
        assert!(shown.contains("[📷 clipboard-1.png]"), "占位不能被正文粘连: {shown}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pasted_file_path_and_link_take_their_own_line() {
        let mut ui = bare("tester");
        ui.clipboard_dir = clipboard_dir("path-line");
        ui.input = "看看这个".into();
        ui.cursor = ui.input.chars().count();

        apply_paste(
            &mut ui,
            Ok(clipboard::Content::Text(
                "/Users/briefguo/Downloads/政立路报价3.13.pdf".into(),
            )),
        );
        assert_eq!(ui.input, "看看这个\n/Users/briefguo/Downloads/政立路报价3.13.pdf ");
        let lines = composer_text(&ui);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].trim_start_matches("❯ "), "看看这个");
        assert!(lines[1].contains("[📄 政立路报价3.13.pdf]"));

        apply_paste(
            &mut ui,
            Ok(clipboard::Content::Text(
                "https://code.maxiot-inc.com/solution/rumi-executor-aide".into(),
            )),
        );
        let lines = composer_text(&ui);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[2].trim(),
            "https://code.maxiot-inc.com/solution/rumi-executor-aide"
        );
        assert!(ui.input.starts_with("看看这个\n"), "已输入的字不能被覆盖");
    }

    #[test]
    fn typing_next_to_a_placeholder_does_not_glue_onto_it() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("type-next");
        ui.clipboard_dir = dir.clone();
        let path = paste_screenshot(&mut ui, [8, 8, 8, 255]);
        let mut history = InputHist::default();
        let mut inflight = None;

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char('好'), KeyModifiers::NONE)),
            &mut history,
            None,
            &mut inflight,
        ));

        // 自动隔一个空格，占位仍认得出是截图。
        assert_eq!(ui.input, format!("{path} 好 "));
        assert!(clipboard_placeholders(&ui));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_without_a_placeholder_still_sends_as_plain_chat() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.clipboard_dir = clipboard_dir("plain");
        ui.input = "没有图的普通消息".into();
        ui.cursor = ui.input.chars().count();
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));

        // 没有占位时走的还是纯文本这条：发 Say，不带图片。
        match rx.try_recv() {
            Ok(ClientMsg::Say { text, .. }) => assert_eq!(text, "没有图的普通消息"),
            other => panic!("应该发 Say，实际 {other:?}"),
        }
        assert!(ui.input.is_empty());
    }

    #[test]
    fn missing_or_oversized_screenshot_keeps_the_draft_and_warns() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let dir = clipboard_dir("broken");
        ui.clipboard_dir = dir.clone();
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        // 文件被清掉了：告警、不发送、输入框原样留着。
        ui.input = format!("{}/clipboard-1.png 还记得吗", dir.to_string_lossy());
        ui.cursor = ui.input.chars().count();
        let draft = ui.input.clone();
        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));
        assert_eq!(ui.input, draft);
        assert!(ui.toast.contains("读不到"));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // 一张超过 10 MiB 的合法 PNG：同样拒发，草稿不丢。
        std::fs::create_dir_all(&dir).unwrap();
        let big = oversized_png();
        assert!(big.len() > rumi_core::protocol::MAX_IMAGE_BYTES);
        std::fs::write(dir.join("clipboard-1.png"), &big).unwrap();
        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight,
        ));
        assert_eq!(ui.input, draft);
        assert!(ui.toast.contains("10 MiB"));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 一张信封合法、总长超 10 MiB 的 PNG：1x1 图再拼一个巨大的附加块。
    fn oversized_png() -> Vec<u8> {
        let mut png = screenshot([1, 2, 3, 255]);
        // 砍掉尾部 12 字节的 IEND，等会儿原样接回去。
        let iend = png.split_off(png.len() - 12);
        let body = vec![b'x'; rumi_core::protocol::MAX_IMAGE_BYTES + 1];
        // CRC 盖的是「块类型 + 数据」，跟 PNG 信封校验用同一套 CRC32。
        let mut crc = flate2::Crc::new();
        crc.update(b"tEXt");
        crc.update(&body);
        png.extend_from_slice(&(body.len() as u32).to_be_bytes());
        png.extend_from_slice(b"tEXt");
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc.sum().to_be_bytes());
        png.extend_from_slice(&iend);
        png
    }

    #[test]
    fn chat_editing_and_paste_stay_in_the_composer() {
        let mut ui = bare("tester");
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
    }

    #[test]
    fn shift_alt_enter_and_ctrl_j_insert_newline_without_sending() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "ab".into();
        ui.cursor = 1;
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            // 终端把 Shift+Enter 上报成 LF 时，crossterm 在原始模式下解成 Ctrl+J。
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            // Apple Terminal 把 Shift+Enter 上报成 ESC CR，crossterm 解成 Alt+Enter。
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        ] {
            assert!(!handle_key(&mut ui, Event::Key(key), &mut history, Some(&tx), &mut inflight));
        }

        // 光标处各插一个换行：内容留在输入框，什么都没发出去。
        assert_eq!(ui.input, "a\n\n\nb");
        assert_eq!(ui.cursor, 4);
        assert!(ui.pending_send.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn enter_submits_multiline_text_intact() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "第一行\n第二行\n第三行".into();
        ui.cursor = ui.input.chars().count();
        let mut history = InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        assert!(!handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut history,
            Some(&tx),
            &mut inflight
        ));

        assert!(ui.input.is_empty());
        match rx.try_recv() {
            Ok(ClientMsg::Say { text, .. }) => assert_eq!(text, "第一行\n第二行\n第三行"),
            other => panic!("期望发出 Say，实际 {other:?}"),
        }
    }

    #[test]
    fn tab_completes_command() {
        let mut ui = bare("tester");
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
    }

    fn detail_link_marks(ui: &UiState) -> Vec<(u16, u16, u16, String)> {
        ui.detail
            .link_marks
            .iter()
            .map(|m| (m.x, m.y, m.w, m.link.target.clone()))
            .collect()
    }

    fn draw_full(ui: &mut UiState, width: u16, height: u16) {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| super::super::frame::draw(frame, ui))
            .expect("draw");
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        use ratatui::crossterm::event::MouseEvent;
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn note_detail_with_links(ui: &mut UiState) {
        ui.note_links = true;
        super::super::detail::open_note(ui, "P-入口");
        ui.detail.seed_note(
            "P-入口",
            "正文 [入口](rumi-note:P-目标) 结束\n\n| 列 | 链接 |\n| --- | --- |\n| a | [表内](rumi-note:P-表内) |\n",
        );
        draw_full(ui, 100, 30);
    }

    #[test]
    fn detail_body_and_table_cell_links_are_clickable() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        for target in ["P-目标", "P-表内"] {
            let mut ui = bare("tester");
            note_detail_with_links(&mut ui);
            let (x, y, _, _) = detail_link_marks(&ui)
                .into_iter()
                .find(|(_, _, _, mark)| mark == target)
                .unwrap_or_else(|| panic!("{target} 应有命中区"));
            let mut hist = InputHist::default();
            let mut inflight = None;
            handle_key(
                &mut ui,
                mouse(MouseEventKind::Down(MouseButton::Left), x, y),
                &mut hist,
                None,
                &mut inflight,
            );
            handle_key(
                &mut ui,
                mouse(MouseEventKind::Up(MouseButton::Left), x, y),
                &mut hist,
                None,
                &mut inflight,
            );
            assert_eq!(
                ui.detail.note_name(),
                Some(target),
                "点击 {target} 应跳转"
            );
            assert_ne!(ui.toast, "已复制选中文案", "点击链接不应走复制");
        }
    }

    #[test]
    fn detail_link_click_survives_pointer_jitter() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let mut ui = bare("tester");
        note_detail_with_links(&mut ui);
        let (x, y, w, target) = detail_link_marks(&ui)
            .into_iter()
            .find(|(_, _, _, target)| target == "P-表内")
            .expect("表格单元格链接应有命中区");
        assert!(w >= 2, "命中区应足够宽：{w}");
        let mut hist = InputHist::default();
        let mut inflight = None;
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
            &mut hist,
            None,
            &mut inflight,
        );
        // 指针在同一个链接命中区内抖了一列：仍按点击处理，不退化成复制选区。
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Drag(MouseButton::Left), x + 1, y),
            &mut hist,
            None,
            &mut inflight,
        );
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Up(MouseButton::Left), x + 1, y),
            &mut hist,
            None,
            &mut inflight,
        );
        assert_eq!(ui.detail.note_name(), Some(target.as_str()));
        assert_ne!(ui.toast, "已复制选中文案");
    }

    #[test]
    fn detail_drag_across_a_link_still_copies_instead_of_navigating() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let mut ui = bare("tester");
        note_detail_with_links(&mut ui);
        let (x, y, _, _) = detail_link_marks(&ui)
            .into_iter()
            .find(|(_, _, _, mark)| mark == "P-目标")
            .expect("正文链接应有命中区");
        let mut hist = InputHist::default();
        let mut inflight = None;
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
            &mut hist,
            None,
            &mut inflight,
        );
        // 拖出链接命中区：这是选区复制，不是点击。
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Drag(MouseButton::Left), x, y + 1),
            &mut hist,
            None,
            &mut inflight,
        );
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Up(MouseButton::Left), x, y + 1),
            &mut hist,
            None,
            &mut inflight,
        );
        assert_eq!(ui.detail.note_name(), Some("P-入口"), "拖选不应跳转");
    }

    #[test]
    fn transcript_and_detail_selections_stay_in_their_own_region() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let mut ui = bare("tester");
        note_detail_with_links(&mut ui);
        let (ox, oy) = ui.transcript_origin;
        let (tw, th) = ui.transcript_size;
        let body = ui.detail.body_area;
        assert!(tw > 0 && th > 0 && !body.is_empty());
        let mut hist = InputHist::default();
        let mut inflight = None;

        // 在对话区按下、拖进详情面板：选区留在对话区，详情面板不起选区。
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Down(MouseButton::Left), ox, oy),
            &mut hist,
            None,
            &mut inflight,
        );
        handle_key(
            &mut ui,
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                body.x + 2,
                body.y + 1,
            ),
            &mut hist,
            None,
            &mut inflight,
        );
        assert!(ui.detail.selection_anchor.is_none(), "详情不应起选区");
        let end = ui.selection_end.expect("对话区应有选区终点");
        assert!(frame::in_transcript(&ui, end.0, end.1) || end.0 <= ox + tw);
        assert!(end.1 < oy + th, "终点不得越出对话区：{end:?}");
        handle_key(
            &mut ui,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                body.x + 2,
                body.y + 1,
            ),
            &mut hist,
            None,
            &mut inflight,
        );

        // 在详情按下、拖回对话区：终点收敛在详情正文内，对话区选区不被改写。
        ui.selection_anchor = None;
        ui.selection_end = None;
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Down(MouseButton::Left), body.x, body.y),
            &mut hist,
            None,
            &mut inflight,
        );
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Drag(MouseButton::Left), ox, oy),
            &mut hist,
            None,
            &mut inflight,
        );
        assert!(ui.selection_anchor.is_none(), "对话区不应起选区");
        let end = ui.detail.selection_end.expect("详情应有选区终点");
        assert!(end.0 >= body.x && end.1 >= body.y, "终点应在详情正文内：{end:?}");
        handle_key(
            &mut ui,
            mouse(MouseEventKind::Up(MouseButton::Left), ox, oy),
            &mut hist,
            None,
            &mut inflight,
        );
    }

    #[test]
    fn copy_prefers_selection_then_copies_multiline_input() {
        let mut ui = bare("tester");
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
    fn enter_submits_chat() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "hello".into();
        ui.cursor = 5;
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(8);

        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            Some(&tx),
            &mut inflight,
        );

        assert!(!quit);
        assert!(ui.input.is_empty());
        assert_eq!(ui.cursor, 0);
        assert_eq!(history, vec!["hello".to_string()]);
        assert!(ui.pending_send.back().is_some_and(|p| p.text == "hello"));
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::Say { .. })));
    }

    #[test]
    fn clicking_note_link_opens_detail_panel_without_touching_input() {
        let mut ui = bare("tester");
        ui.input = "旧内容".into();
        ui.cursor = 3;
        ui.comp_key = "#旧".into();
        ui.comp_i = 2;
        ui.notice_focus = Some(7);
        ui.link_marks.push(super::super::state::LinkHit {
            x: 0,
            y: 0,
            w: 3,
            link: crate::presentation::links::DictLink {
                kind: crate::presentation::links::LinkKind::Note,
                target: "P-决策板".into(),
            },
        });
        assert!(click_link(&mut ui, None, 1, 0));
        assert_eq!(ui.input, "旧内容");
        assert_eq!(ui.cursor, 3);
        assert!(ui.toast.is_empty());
        assert_eq!(ui.comp_key, "#旧");
        assert_eq!(ui.comp_i, 2);
        assert!(ui.notice_focus.is_none());
        assert!(matches!(
            ui.detail.open,
            Some(super::super::detail::Target::Note(ref name)) if name == "P-决策板"
        ));
    }

    #[test]
    fn clicking_task_link_opens_detail_panel_without_toast() {
        let mut ui = bare("tester");
        ui.link_marks.push(super::super::state::LinkHit {
            x: 0,
            y: 0,
            w: 3,
            link: crate::presentation::links::DictLink {
                kind: crate::presentation::links::LinkKind::Task,
                target: "1a25d522e35-2b61".into(),
            },
        });
        assert!(click_link(&mut ui, None, 1, 0));
        assert!(ui.toast.is_empty());
        assert!(ui.input.is_empty());
        assert!(matches!(
            ui.detail.open,
            Some(super::super::detail::Target::Task(ref id)) if id == "1a25d522e35-2b61"
        ));
    }

    #[test]
    fn clicking_cron_link_opens_detail_panel() {
        let mut ui = bare("tester");
        ui.link_marks.push(super::super::state::LinkHit {
            x: 0,
            y: 0,
            w: 3,
            link: crate::presentation::links::DictLink {
                kind: crate::presentation::links::LinkKind::Cron,
                target: "每日巡检".into(),
            },
        });
        assert!(click_link(&mut ui, None, 1, 0));
        assert!(ui.toast.is_empty());
        assert!(ui.input.is_empty());
        assert!(matches!(
            ui.detail.open,
            Some(super::super::detail::Target::Cron(ref name)) if name == "每日巡检"
        ));
    }

    #[test]
    fn clicking_link_inside_detail_panel_navigates_with_history() {
        let mut ui = bare("tester");
        super::super::detail::open_note(&mut ui, "P-入口");
        ui.detail.link_marks.push(super::super::state::LinkHit {
            x: 40,
            y: 3,
            w: 6,
            link: crate::presentation::links::DictLink {
                kind: crate::presentation::links::LinkKind::Note,
                target: "P-目标".into(),
            },
        });
        assert!(click_detail_link(&mut ui, None, 42, 3));
        assert_eq!(ui.detail.note_name(), Some("P-目标"));
        assert!(super::super::detail::go_back(&mut ui, None));
        assert_eq!(ui.detail.note_name(), Some("P-入口"));
    }

    #[test]
    fn esc_closes_detail_panel_before_interrupting_run() {
        let mut ui = bare("tester");
        ui.detail.open = Some(super::super::detail::Target::Note("P-决策板".into()));
        let mut history = Vec::new();
        let mut hist_pos = None;
        let mut inflight = None;
        let quit = room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut history,
            &mut hist_pos,
            None,
            &mut inflight,
        );
        assert!(!quit);
        assert!(!ui.detail.is_open());
        assert!(ui.toast.is_empty());
    }

    #[test]
    fn retired_commands_are_not_wrapped_or_sent() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        ui.input = "!rumi executor list".into();
        ui.cursor = ui.input.chars().count();
        let (tx, mut rx) = mpsc::channel(4);
        room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Vec::new(),
            &mut None,
            Some(&tx),
            &mut None,
        );
        assert!(ui.toast.contains("会话命令已移除"));
        assert!(ui.pending_send.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clicking_status_badge_opens_active_tasks_and_esc_returns_from_task_detail() {
        let mut ui = bare("tester");
        ui.status_marks.push(super::super::state::StatusHit {
            x: 10,
            y: 23,
            w: 6,
            kind: super::super::state::StatusBadgeKind::Doing,
        });
        assert!(click_status(&mut ui, 12, 23));
        assert_eq!(
            ui.detail.open,
            Some(super::super::detail::Target::ActiveTasks(
                super::super::state::StatusBadgeKind::Doing
            ))
        );
        // 从清单进入具体任务详情，Esc 先退回清单，再按 Esc 关闭面板。
        super::super::detail::navigate_task(&mut ui, "card-run-1", None);
        assert_eq!(
            ui.detail.open,
            Some(super::super::detail::Target::Task("card-run-1".into()))
        );
        assert!(super::super::detail::key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
            |_, _, _| {},
        ));
        assert_eq!(
            ui.detail.open,
            Some(super::super::detail::Target::ActiveTasks(
                super::super::state::StatusBadgeKind::Doing
            ))
        );
        assert!(super::super::detail::key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
            |_, _, _| {},
        ));
        assert!(!ui.detail.is_open());
    }

    #[test]
    fn pasted_file_path_under_slash_is_tagged_and_sent_as_chat() {
        let mut ui = bare("tester");
        ui.name = "tester".into();
        let input = "/Users/briefguo/Documents/个人/政立路报价3.13.pdf  这个呢";
        ui.input = input.into();
        ui.cursor = ui.input.chars().count();
        let (shown, _) = super::super::attachments::display(&ui.input, 0);
        assert_eq!(shown, "[📄 政立路报价3.13.pdf]  这个呢");

        let (tx, mut rx) = mpsc::channel(4);
        room_key_tracked(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Vec::new(),
            &mut None,
            Some(&tx),
            &mut None,
        );
        assert!(!ui.toast.starts_with("未知命令"), "{}", ui.toast);
        match rx.try_recv() {
            Ok(ClientMsg::Say { text, .. }) => assert!(text.contains(input), "{text}"),
            other => panic!("应当当正文发送，实际 {other:?}"),
        }
    }
}
