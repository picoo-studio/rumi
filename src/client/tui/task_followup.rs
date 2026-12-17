//! 详情页底部的追问行：常驻一行占位，按 `i` 进输入（评论／追加）。
//!
//! 这一页不新造协议：渲染复用 `composer` 的提示符与光标口径，编辑复用 `attachments`
//! 的字符与光标原语，投递复用 `task_ops::continue_message` → hub `continue_task` 那条路。
//! 卡上有运行体：直接投进正在跑的那一轮（`agent::followup::push`），与改动前一致。
//! 卡上没有运行体（待开始／暂停）：先攒住，静默窗口到了再交给 hub「带上输入重启」，
//! 不新建卡、不改卡原有目标与验收原文。

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use rumi_core::protocol::ClientMsg;

use super::{attachments, composer, paint, UiState};

/// 底栏最少几行：空一行 → 上线 → 一行输入 → 下线。提示行在全局底行，不占详情列。
const MIN_ROWS: u16 = 4;
/// 正文最少保留的行数；低于这个数就不让位，正文优先。
const MIN_BODY: u16 = 4;
/// 卡上没有运行体：连发追问合成一次重启，最后一句话打完再等这么久。
pub(super) const RESTART_DEBOUNCE_MS: u64 = 3_000;

/// 追问草稿：跟着选中的卡走，换卡即作废。
pub(super) struct Draft {
    pub(super) task_id: String,
    pub(super) text: String,
    pub(super) cursor: usize,
    /// 焦点在输入行：键都进文本。Esc 只退焦点，不清空已经打的字。
    pub(super) focused: bool,
}

/// 攒着等重启的追问：卡上没有运行体时先收在这里，静默窗口到了再一次性发。
pub(super) struct Restart {
    task_id: String,
    lines: Vec<String>,
    due_ms: u64,
}

/// 从详情列底部切出追问底栏：`band` 行（上线 + 输入行 + 下线 + 可选控件行）。
///
/// 区域太矮就把底栏压到「正文最少保留」为止，压不到三行就不切，正文优先。
pub(super) fn reserve(area: Rect, band: u16) -> (Rect, Option<Rect>) {
    let band = band.min(area.height.saturating_sub(MIN_BODY));
    if band < MIN_ROWS {
        return (area, None);
    }
    let body = Rect {
        height: area.height - band,
        ..area
    };
    let strip = Rect {
        y: area.y + body.height,
        height: band,
        ..area
    };
    (body, Some(strip))
}

/// 追问输入要占几行：没聚焦就是一行占位，聚焦时跟对话页一样按折行数算。
pub(super) fn input_rows(ui: &UiState, cols: u16) -> u16 {
    let cols = cols.max(1) as usize;
    match &ui.tasks.followup {
        Some(draft) => {
            composer::followup_rows(ui, cols, &draft.text, draft.cursor, draft.focused) as u16
        }
        None => 1,
    }
}

/// 详情列底部整条带要几行：空一行 + 上线 + 输入行 + 下线 + 控件行（有待确认才有）。
pub(super) fn band_rows(ui: &UiState, cols: u16, controls: bool) -> u16 {
    3 + input_rows(ui, cols) + u16::from(controls)
}

/// 底栏各行位置：顺序固定，空一行 → 上线 → 追问输入（1..6 行）→ 下线 → 可点控件。
/// 跟 current 页一个排法：上方一条线、输入、下方一条线，底部贴着提示行不动；
/// 顶上那一行空着，正文末行不贴着分隔线。
pub(super) struct Rows {
    pub(super) rule_top: Rect,
    pub(super) input: Rect,
    pub(super) rule_bottom: Rect,
    pub(super) controls: Rect,
}

/// 把 [`reserve`] 切出的 strip 摊成各行；控件行没有时高度为 0。
/// 首行是空行，不占任何矩形：正文末行与上分隔线之间就靠它隔开。
pub(super) fn rows(strip: Rect, input_rows: u16, controls: bool) -> Rows {
    let input_rows = input_rows.max(1);
    let row = |offset: u16, height: u16| Rect {
        y: strip.y.saturating_add(offset),
        height,
        ..strip
    };
    let rule_top = 1;
    let input = rule_top + 1;
    let rule_bottom = input + input_rows;
    Rows {
        rule_top: row(rule_top, 1),
        input: row(input, input_rows),
        rule_bottom: row(rule_bottom, 1),
        controls: row(rule_bottom + 1, u16::from(controls)),
    }
}

/// 提示符宽度（列）：追问行的字从提示符后面起，绘制要把这一截让到左边去。
pub(super) fn prompt_width() -> u16 {
    UnicodeWidthStr::width(paint::PROMPT).max(1) as u16
}

/// 追问行的绘制区：正文阅读区再左移一个提示符宽、宽度加同宽，
/// 让 `❯` 挂在正文左留白里、打出的字首列正好落在正文左缘，右缘与正文右缘齐。
/// 详情列贴到终端最左（左移不出去）时按能移的列数移，不越界。
pub(super) fn paint_band(inner: Rect) -> Rect {
    let x = inner.x.saturating_sub(prompt_width());
    Rect {
        x,
        width: inner.width.saturating_add(inner.x.saturating_sub(x)),
        ..inner
    }
}

/// 详情页有选中卡就有一行追问占位：默认不聚焦，按 `i`／回车才进输入。
///
/// 换卡即作废（旧草稿不投给新卡），作废时把上一张卡没提交的字说一声，不静默吞掉。
pub(super) fn ensure(ui: &mut UiState) {
    let Some(id) = ui.tasks.selected_id().map(str::to_string) else {
        ui.tasks.followup = None;
        return;
    };
    if ui
        .tasks
        .followup
        .as_ref()
        .is_some_and(|draft| draft.task_id == id)
    {
        return;
    }
    let dropped = ui
        .tasks
        .followup
        .take()
        .is_some_and(|draft| !draft.text.trim().is_empty());
    if super::cron::is_booking(&id) {
        // 预约行只读：不建草稿，画一行提示，键照旧交给导航。
        if dropped {
            ui.toast = "预约行只读，换一张卡再追问".into();
        }
        return;
    }
    if dropped {
        ui.toast = "换卡了：上一张卡没提交的追问已作废".into();
    }
    ui.tasks.followup = Some(Draft {
        task_id: id,
        text: String::new(),
        cursor: 0,
        focused: false,
    });
}

/// 点一下输入行、或按回车：回到输入态（内容不动）。
pub(super) fn focus(ui: &mut UiState) -> bool {
    ensure(ui);
    let Some(draft) = ui.tasks.followup.as_mut() else {
        return false;
    };
    draft.focused = true;
    true
}

pub(super) fn focused(ui: &UiState) -> bool {
    ui.tasks
        .followup
        .as_ref()
        .is_some_and(|draft| draft.focused)
}

/// 这一页的追问键：命中返回 true，其余交回既有键位（翻页、换卡、切页照旧）。
pub(super) fn key(ui: &mut UiState, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    // 回答焦点在前一步已把键吃走（`answer_key_event` 先跑），这里不必再判。
    ensure(ui);
    let Some(draft) = ui.tasks.followup.as_ref() else {
        // 预约行（或没有选中卡）：这个键不归输入行，导航照旧。
        return false;
    };
    if !draft.focused {
        // 没在输入：只认 i／回车进来，其余键一个都不吃，j／k／PgUp／PgDn 全部照旧。
        if key.kind != KeyEventKind::Press {
            return false;
        }
        return match key.code {
            KeyCode::Enter => focus(ui),
            KeyCode::Char('i' | 'I') if !key.modifiers.contains(KeyModifiers::CONTROL) => focus(ui),
            _ => false,
        };
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    match key.code {
        KeyCode::Esc => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                draft.focused = false;
            }
            ui.toast = "已退出输入（内容还在）：j／k 翻卡，i 或回车回到输入".into();
        }
        // 与对话页一致：Shift+Enter 换行，Enter 才是提交。
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                super::input::insert_at(&mut draft.text, &mut draft.cursor, '\n');
            }
        }
        KeyCode::Enter => submit(ui, net),
        KeyCode::Backspace => erase(ui, false),
        KeyCode::Delete => erase(ui, true),
        KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => move_cursor(ui, key.code),
        // 聚焦时上下不翻卡：对话页的上下是历史／补全，追问行没有这两样，
        // 吞掉按键，免得换卡把没提交的草稿作废。
        KeyCode::Up | KeyCode::Down => {}
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                let bytes = super::input::byte_at(&draft.text, draft.cursor);
                draft.text.replace_range(..bytes, "");
                draft.cursor = 0;
            }
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                delete_word(&mut draft.text, &mut draft.cursor);
            }
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                let bytes = super::input::byte_at(&draft.text, draft.cursor);
                draft.text.truncate(bytes);
            }
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                draft.cursor = 0;
            }
        }
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                draft.cursor = draft.text.chars().count();
            }
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                super::input::insert_at(&mut draft.text, &mut draft.cursor, c);
            }
        }
        _ => return false,
    }
    true
}

/// 粘贴进追问草稿：只收文本（投递协议不带图片），换行符归一后插在光标处。
pub(super) fn paste(ui: &mut UiState, content: Result<super::clipboard::Content, String>) {
    match content {
        Ok(super::clipboard::Content::Text(text)) => {
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            if let Some(draft) = ui.tasks.followup.as_mut() {
                let at = super::input::byte_at(&draft.text, draft.cursor);
                draft.text.insert_str(at, &text);
                draft.cursor += text.chars().count();
                ui.toast.clear();
            }
        }
        Ok(super::clipboard::Content::Image(_)) => {
            ui.toast = "追问只接受文本，图片未粘贴".into();
        }
        Err(error) => ui.toast = error,
    }
}

/// Ctrl-W：删光标前一个词，先跳过空白再吃非空白，与对话页同口径。
fn delete_word(text: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = *cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    let start = super::input::byte_at(text, i);
    let end = super::input::byte_at(text, *cursor);
    text.replace_range(start..end, "");
    *cursor = i;
}

/// 画追问输入这几行：聚焦时走 composer 的光标行（多行向上撑开），
/// 没聚焦只给一行 dim 提示（预约行另一套），不画光标。
///
/// `cols` 是折行宽度，由调用方按正文宽（`detail_inner(strip).width`）给：
/// 绘制区为了放下提示符往左加宽了一截，折行不能跟着加宽，否则右缘会压到右留白。
pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, row: Rect, cols: u16) {
    let inner = paint::detail_inner(row);
    if inner.is_empty() {
        return;
    }
    let band = paint_band(inner);
    frame.render_widget(Clear, band);
    let cols = cols.max(1) as usize;
    let lines = match &ui.tasks.followup {
        Some(draft) if draft.focused => {
            composer::followup_lines(ui, cols, &draft.text, draft.cursor)
        }
        Some(draft) => vec![composer::followup_idle(ui, &draft.text)],
        None => vec![composer::followup_hold(ui)],
    };
    let focused_draft = ui
        .tasks
        .followup
        .as_ref()
        .filter(|draft| draft.focused)
        .map(|draft| (draft.text.clone(), draft.cursor));
    if let Some((text, cursor)) = focused_draft {
        let (crow, ccol) = composer::followup_cursor_offset(ui, cols, &text, cursor);
        let y = band.y.saturating_add(crow as u16);
        if y < band.bottom() {
            ui.followup_cursor = Some((band.x.saturating_add(ccol as u16), y));
        }
    }
    frame.render_widget(Paragraph::new(lines), band);
}

/// 攒着的重启还差多久：主循环拿它当定时器；没有攒着的返回 None。
pub(super) fn restart_wait(ui: &UiState) -> Option<Duration> {
    let pending = ui.tasks.restart.as_ref()?;
    let now = rumi_core::protocol::now_ms();
    Some(Duration::from_millis(
        pending.due_ms.saturating_sub(now).max(1),
    ))
}

/// 到点把攒住的追问发出去：一条消息，hub 侧按卡当前状态重启。发出去返回 true。
pub(super) fn flush_restart(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(pending) = ui.tasks.restart.as_ref() else {
        return false;
    };
    if rumi_core::protocol::now_ms() < pending.due_ms {
        return false;
    }
    send_restart(ui, net)
}

fn erase(ui: &mut UiState, right: bool) {
    if let Some(draft) = ui.tasks.followup.as_mut() {
        attachments::erase(&mut draft.text, &mut draft.cursor, right);
    }
}

fn move_cursor(ui: &mut UiState, code: KeyCode) {
    let Some(draft) = ui.tasks.followup.as_mut() else {
        return;
    };
    draft.cursor = match code {
        KeyCode::Left => attachments::step(&draft.text, draft.cursor, false),
        KeyCode::Right => attachments::step(&draft.text, draft.cursor, true),
        KeyCode::Home => 0,
        KeyCode::End => draft.text.chars().count(),
        _ => draft.cursor,
    };
}

/// 投递：卡上有运行中的 job 就插进这一轮；没有就先攒住，静默窗口到了带上输入重启。
fn submit(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(draft) = ui.tasks.followup.as_ref() else {
        return;
    };
    let text = draft.text.trim().to_string();
    let task_id = draft.task_id.clone();
    if text.is_empty() {
        ui.toast = "追问内容为空，未投递".into();
        return;
    }
    let live = ui
        .tasks
        .selected_task()
        .filter(|task| task.id == task_id)
        .map(|task| (task.status.clone(), task.job_id.is_empty()));
    let Some((status, no_job)) = live else {
        ui.toast = "先选中任务".into();
        return;
    };
    if matches!(crate::task_ops::card_command(&text), Ok(None))
        && (no_job
            || !matches!(
                status.as_str(),
                "inflight" | "running" | "tool-wait" | "waiting"
            ))
    {
        buffer_restart(ui, net, task_id, text);
        return;
    }
    let msg = crate::task_ops::continue_message(&task_id, "", &text);
    match net {
        Some(tx) if tx.try_send(msg).is_ok() => {
            clear_text(ui);
            ui.toast = format!("已追问任务 {task_id}：{text}");
        }
        _ => ui.toast = "追问没发出去，请检查连接".into(),
    }
}

/// 收下一条待重启的追问：同一张卡连发只合成一次，静默窗口跟着最后一句话走。
fn buffer_restart(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    task_id: String,
    text: String,
) {
    let due = rumi_core::protocol::now_ms().saturating_add(RESTART_DEBOUNCE_MS);
    if let Some(pending) = ui
        .tasks
        .restart
        .as_mut()
        .filter(|pending| pending.task_id == task_id)
    {
        pending.lines.push(text);
        pending.due_ms = due;
    } else {
        // 换了卡：先把上一张的送走，再攒这张的。
        if ui.tasks.restart.is_some() {
            send_restart(ui, net);
        }
        ui.tasks.restart = Some(Restart {
            task_id,
            lines: vec![text],
            due_ms: due,
        });
    }
    clear_text(ui);
    ui.toast = format!(
        "卡没在跑：已收下追问，{} 秒后带上输入重启（连发只拉一次）",
        RESTART_DEBOUNCE_MS / 1000
    );
}

/// 发一条带输入重启：hub 侧追加要求后按卡的状态 start／resume，不新建卡。
fn send_restart(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(pending) = ui.tasks.restart.take() else {
        return false;
    };
    let text = pending.lines.join("\n");
    let msg = crate::task_ops::continue_message(&pending.task_id, "", &text);
    match net {
        Some(tx) if tx.try_send(msg).is_ok() => {
            ui.toast = format!("已追问任务 {}：带上输入重启", pending.task_id);
            true
        }
        _ => {
            // 没发出去就把字还给输入框，不静默丢。
            if let Some(draft) = ui
                .tasks
                .followup
                .as_mut()
                .filter(|draft| draft.task_id == pending.task_id)
            {
                if !draft.text.is_empty() {
                    draft.text.push('\n');
                }
                draft.text.push_str(&text);
                draft.cursor = draft.text.chars().count();
            }
            ui.toast = "重启没发出去，追问留在输入框里，回车再试".into();
            false
        }
    }
}

fn clear_text(ui: &mut UiState) {
    if let Some(draft) = ui.tasks.followup.as_mut() {
        draft.text.clear();
        draft.cursor = 0;
        // 投递完就收起：再写按 i，不把焦点留在输入行上。
        draft.focused = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_ui(text: &str, cursor: usize) -> UiState {
        let mut ui = super::super::state::bare("tester");
        let task: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
            "id": "t1", "job_id": "t1", "scope": "room", "from": "alice", "runner": "mac/rumi",
            "title": "标题", "status": "running", "result": "", "updated_ms": 1, "steps": []
        }))
        .unwrap();
        ui.tasks.sync(vec![task]);
        super::super::tasks::open_task(&mut ui, "t1");
        assert!(focus(&mut ui));
        let draft = ui.tasks.followup.as_mut().unwrap();
        draft.text = text.into();
        draft.cursor = cursor;
        ui
    }

    fn press(ui: &mut UiState, code: KeyCode, modifiers: KeyModifiers) -> bool {
        key(ui, KeyEvent::new(code, modifiers), None)
    }

    #[test]
    fn shift_enter_inserts_newline_without_submitting() {
        let mut ui = draft_ui("在吗", 2);
        assert!(press(&mut ui, KeyCode::Enter, KeyModifiers::SHIFT));
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "在吗\n");
        assert_eq!(draft.cursor, 3);
        assert!(draft.focused);
    }

    #[test]
    fn ctrl_word_and_line_editing_match_the_chat_composer() {
        let mut ui = draft_ui("hello world", 11);
        assert!(press(&mut ui, KeyCode::Char('w'), KeyModifiers::CONTROL));
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "hello ");
        assert_eq!(draft.cursor, 6);
        assert!(press(&mut ui, KeyCode::Char('u'), KeyModifiers::CONTROL));
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "");
        assert_eq!(draft.cursor, 0);

        let mut ui = draft_ui("中文 草稿", 5);
        assert!(press(&mut ui, KeyCode::Char('w'), KeyModifiers::CONTROL));
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "中文 ");
        assert_eq!(draft.cursor, 3);
        assert!(press(&mut ui, KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(ui.tasks.followup.as_ref().unwrap().text, "中文 ");
        assert!(press(&mut ui, KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(ui.tasks.followup.as_ref().unwrap().cursor, 0);
        assert!(press(&mut ui, KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(ui.tasks.followup.as_ref().unwrap().cursor, 3);
    }

    #[test]
    fn paste_inserts_normalized_text_at_cursor_and_rejects_images() {
        let mut ui = draft_ui("ab", 1);
        paste(
            &mut ui,
            Ok(super::super::clipboard::Content::Text("x\r\ny\rz".into())),
        );
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "ax\ny\nzb");
        assert_eq!(draft.cursor, 6);
        paste(
            &mut ui,
            Ok(super::super::clipboard::Content::Image(
                rumi_core::protocol::Image {
                    data: String::new(),
                    mime_type: "image/png".into(),
                },
            )),
        );
        assert_eq!(ui.tasks.followup.as_ref().unwrap().text, "ax\ny\nzb");
        assert_eq!(ui.toast, "追问只接受文本，图片未粘贴");
        paste(&mut ui, Err("剪贴板没有内容".into()));
        assert_eq!(ui.toast, "剪贴板没有内容");
    }

    #[test]
    fn up_down_stay_on_the_card_while_typing() {
        let mut ui = draft_ui("草稿", 2);
        assert!(press(&mut ui, KeyCode::Up, KeyModifiers::NONE));
        assert!(press(&mut ui, KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.tasks.selected_id(), Some("t1"));
        let draft = ui.tasks.followup.as_ref().unwrap();
        assert_eq!(draft.text, "草稿");
        assert!(draft.focused);
    }

    #[test]
    fn bar_is_two_rules_around_the_input() {
        let area = Rect::new(2, 5, 40, 20);
        let (body, strip) = reserve(area, MIN_ROWS);
        let strip = strip.expect("够高就该切出底栏");
        assert_eq!(strip.height, MIN_ROWS);
        assert_eq!(body.height + MIN_ROWS, area.height);
        let rows = rows(strip, 1, false);
        // 空一行 → 线 → 输入 → 线。
        assert_eq!(rows.rule_top.y, strip.y + 1);
        assert_eq!(rows.input.y, strip.y + 2);
        assert_eq!(rows.input.height, 1);
        assert_eq!(rows.rule_bottom.y, strip.y + 3);
        assert_eq!(rows.rule_bottom.y + 1, strip.y + strip.height);
        assert_eq!(rows.controls.height, 0);
        for row in [rows.rule_top, rows.input, rows.rule_bottom] {
            assert_eq!((row.x, row.width), (area.x, area.width));
        }
    }

    #[test]
    fn multi_line_input_grows_upward_and_controls_take_one_row() {
        let strip = Rect::new(0, 10, 40, 7);
        let rows = rows(strip, 3, true);
        assert_eq!(rows.input.height, 3);
        assert_eq!(rows.input.y, strip.y + 2);
        assert_eq!(rows.rule_bottom.y, strip.y + 5);
        assert_eq!(rows.controls.y, strip.y + 6);
        assert_eq!(rows.controls.y + 1, strip.y + strip.height);
    }

    #[test]
    fn followup_text_starts_at_body_left_edge() {
        let area = Rect::new(0, 0, 100, 20);
        let (body_area, strip) = reserve(area, MIN_ROWS);
        let strip = strip.expect("够高就该切出底栏");
        let body = paint::detail_inner(body_area);
        let rows = rows(strip, 1, false);
        let band = paint_band(paint::detail_inner(strip));
        // 提示符挂在正文左留白里，打出的字首列正好是正文左缘。
        assert_eq!(band.x + prompt_width(), body.x);
        // 右缘不越过正文右缘：绘制区盖得住正文宽，折行宽仍按正文宽算。
        assert!(band.x + band.width >= body.x + body.width);
        // 两条分隔线跟正文同宽，不再通栏。
        for rule in [rows.rule_top, rows.rule_bottom] {
            let line = paint::detail_inner(rule);
            assert_eq!((line.x, line.width), (body.x, body.width));
        }
        // 正文末行与上分隔线之间正好一行空行。
        assert_eq!(rows.rule_top.y, strip.y + 1);
        assert_eq!(strip.y, body_area.y + body_area.height);
    }

    #[test]
    fn narrow_columns_keep_followup_inside_the_column() {
        for width in [30u16, 24, 10] {
            let area = Rect::new(0, 0, width, 20);
            let (body_area, strip) = reserve(area, MIN_ROWS);
            let Some(strip) = strip else { continue };
            let body = paint::detail_inner(body_area);
            let band = paint_band(paint::detail_inner(strip));
            assert!(band.width >= 1, "宽度 {width} 宽度归零");
            assert!(
                band.x >= area.x && band.x + band.width <= area.right(),
                "宽度 {width} 绘制区越出详情列：{band:?}"
            );
            assert!(
                band.x + prompt_width() <= body.x + body.width,
                "宽度 {width} 字压在正文外面：{band:?}"
            );
        }
    }

    #[test]
    fn short_area_keeps_body_priority() {
        let short = Rect::new(0, 0, 40, MIN_ROWS + MIN_BODY - 1);
        assert!(reserve(short, MIN_ROWS).1.is_none());
        assert_eq!(reserve(short, MIN_ROWS).0, short);
        let tall = Rect::new(0, 0, 40, MIN_ROWS + MIN_BODY);
        assert_eq!(reserve(tall, MIN_ROWS).0.height, MIN_BODY);
        // 底栏想占更多，最多占到「正文最少保留」为止。
        let squashed = reserve(Rect::new(0, 0, 40, 8), 6);
        assert_eq!(squashed.1.expect("压到 4 行仍够切").height, 4);
    }
}
