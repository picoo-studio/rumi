//! 详情页底部的追问行：常驻一行、默认聚焦，进来就能直接打字。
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

use rumi_core::protocol::ClientMsg;

use super::{attachments, composer, paint, UiState};

/// 底栏让出的行数：空一行间距 → 追问输入 → 分隔线 → 可点控件 → 操作提示。
const RESERVE: u16 = 5;
/// 正文最少保留的行数；低于这个数就不让位，正文优先。
const MIN_BODY: u16 = 4;
/// 卡上没有运行体：连发追问合成一次重启，最后一句话打完再等这么久。
pub(super) const RESTART_DEBOUNCE_MS: u64 = 3_000;

/// 追问草稿：跟着选中的卡走，换卡即作废。
pub(super) struct Draft {
    task_id: String,
    text: String,
    cursor: usize,
    /// 焦点在输入行：键都进文本。Esc 只退焦点，不清空已经打的字。
    focused: bool,
}

/// 攒着等重启的追问：卡上没有运行体时先收在这里，静默窗口到了再一次性发。
pub(super) struct Restart {
    task_id: String,
    lines: Vec<String>,
    due_ms: u64,
}

/// 从详情列底部切出追问行。区域太矮就不切。
pub(super) fn reserve(area: Rect) -> (Rect, Option<Rect>) {
    if area.height < RESERVE + MIN_BODY {
        return (area, None);
    }
    let body = Rect {
        height: area.height - RESERVE,
        ..area
    };
    let strip = Rect {
        y: area.y + body.height,
        height: RESERVE,
        ..area
    };
    (body, Some(strip))
}

/// 底栏四行的位置：顺序固定，输入 → 分隔线 → 可点控件 → 操作提示；
/// 第 0 行留空当间距，正文与输入行之间不贴着。
pub(super) struct Rows {
    pub(super) input: Rect,
    pub(super) rule: Rect,
    pub(super) controls: Rect,
    pub(super) hint: Rect,
}

/// 把 [`reserve`] 切出的 strip 摊成四行；各处自己套 `detail_inner` 留白。
pub(super) fn rows(strip: Rect) -> Rows {
    let row = |offset: u16| Rect {
        y: strip.y.saturating_add(offset),
        height: 1,
        ..strip
    };
    Rows {
        input: row(1),
        rule: row(2),
        controls: row(3),
        hint: row(4),
    }
}

/// 详情页有选中卡就有一行能打的输入：进来零按键，默认聚焦。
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
        focused: true,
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

/// 这一页的追问键：命中返回 true，其余交回既有键位（翻页、换卡、切页照旧）。
pub(super) fn key(ui: &mut UiState, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    // 回答焦点在前一步已把键吃走（`answer_key_event` 先跑），这里不必再判。
    ensure(ui);
    let Some(draft) = ui.tasks.followup.as_ref() else {
        // 预约行（或没有选中卡）：这个键不归输入行，导航照旧。
        return false;
    };
    if !draft.focused {
        // 退了焦点：只认回车回到输入，其余键一个都不吃，j／k／PgUp／PgDn 全部恢复。
        if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter {
            return focus(ui);
        }
        return false;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    match key.code {
        KeyCode::Esc => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                draft.focused = false;
            }
            ui.toast = "已退出输入（内容还在）：j／k 翻卡，回车回到输入".into();
        }
        KeyCode::Enter => submit(ui, net),
        KeyCode::Backspace => erase(ui, false),
        KeyCode::Delete => erase(ui, true),
        KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => move_cursor(ui, key.code),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(draft) = ui.tasks.followup.as_mut() {
                super::input::insert_at(&mut draft.text, &mut draft.cursor, c);
            }
        }
        _ => return false,
    }
    true
}

/// 画那一行：聚焦时走 composer 的光标行，没有草稿（预约行）时只给一行 dim 占位。
pub(super) fn draw(frame: &mut Frame, ui: &UiState, row: Rect) {
    frame.render_widget(Clear, row);
    let inner = paint::detail_inner(row);
    if inner.is_empty() {
        return;
    }
    let cols = inner.width.max(1) as usize;
    let lines = match &ui.tasks.followup {
        Some(draft) => composer::followup_lines(ui, cols, &draft.text, draft.cursor),
        None => vec![composer::followup_hold(ui)],
    };
    frame.render_widget(Paragraph::new(lines), inner);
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
    if no_job
        || !matches!(
            status.as_str(),
            "inflight" | "running" | "tool-wait" | "waiting"
        )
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_has_four_rows_in_fixed_order() {
        let area = Rect::new(2, 5, 40, 20);
        let (body, strip) = reserve(area);
        let strip = strip.expect("够高就该切出底栏");
        assert_eq!(strip.height, RESERVE);
        assert_eq!(body.height + RESERVE, area.height);
        let rows = rows(strip);
        // 第 0 行留空当间距，输入行不贴着正文。
        assert_eq!(rows.input.y, strip.y + 1);
        assert_eq!(rows.rule.y, strip.y + 2);
        assert_eq!(rows.controls.y, strip.y + 3);
        assert_eq!(rows.hint.y, strip.y + 4);
        assert_eq!(rows.hint.y + 1, strip.y + strip.height);
        // 四行都按详情列宽排，宽度一致，不跨到整屏。
        for row in [rows.input, rows.rule, rows.controls, rows.hint] {
            assert_eq!((row.x, row.width, row.height), (area.x, area.width, 1));
        }
    }

    #[test]
    fn short_area_keeps_body_priority() {
        let short = Rect::new(0, 0, 40, RESERVE + MIN_BODY - 1);
        assert!(reserve(short).1.is_none());
        assert_eq!(reserve(short).0, short);
        let tall = Rect::new(0, 0, 40, RESERVE + MIN_BODY);
        assert_eq!(reserve(tall).0.height, MIN_BODY);
    }
}
