//! 详情页底部的追问行：常驻一行，`f` 进入输入，回车投递，Esc 取消。
//!
//! 这一页只加一层入口，不新造协议：渲染复用 `composer` 的提示符与光标口径，
//! 编辑复用 `attachments` 的字符与光标原语，投递复用列表页 `c` 键那条
//! `task_ops::continue_message` → hub `continue_task` → `agent::followup::push` 的路。
//! 卡上没有在跑的 job 时只回一句提示：不改卡、不新建卡、不静默丢弃。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use tokio::sync::mpsc;

use rumi_core::protocol::ClientMsg;

use super::{attachments, composer, paint, UiState};

/// 底栏让出的行数：输入行上面留一行空白。
const RESERVE: u16 = 2;
/// 正文最少保留的行数；低于这个数就不让位，正文优先。
const MIN_BODY: u16 = 4;

/// 追问草稿：跟着选中的卡走，换卡即作废。
pub(super) struct Draft {
    task_id: String,
    text: String,
    cursor: usize,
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

/// 画那一行：聚焦时走 composer 的光标行，未聚焦时只给一行 dim 占位。
pub(super) fn draw(frame: &mut Frame, ui: &UiState, strip: Rect) {
    frame.render_widget(Clear, strip);
    let row = Rect {
        y: strip.y + strip.height.saturating_sub(1),
        height: 1,
        ..strip
    };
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

/// 这一页的追问键：命中返回 true，其余交回既有键位（翻页、换卡、切页照旧）。
pub(super) fn key(ui: &mut UiState, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    // 回答焦点在前一步已把键吃走（`answer_key_event` 先跑），这里不必再判。
    if ui.tasks.followup.is_none() {
        if key.kind != KeyEventKind::Press
            || key.code != KeyCode::Char('f')
            || !key.modifiers.is_empty()
        {
            return false;
        }
        let Some(id) = ui.tasks.selected_id().map(str::to_string) else {
            ui.toast = "先选中任务".into();
            return true;
        };
        if super::cron::is_booking(&id) {
            ui.toast = "预约行只读，Enter 查看定时".into();
            return true;
        }
        ui.tasks.followup = Some(Draft {
            task_id: id,
            text: String::new(),
            cursor: 0,
        });
        return true;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    // 换卡即作废草稿：上下键仍然换卡，不把上一张的草稿投给这一张。
    if ui
        .tasks
        .followup
        .as_ref()
        .is_some_and(|draft| Some(draft.task_id.as_str()) != ui.tasks.selected_id())
    {
        ui.tasks.followup = None;
        return false;
    }
    match key.code {
        KeyCode::Esc => {
            ui.tasks.followup = None;
            ui.toast = "已取消追问".into();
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

/// 投递：只在卡上有在跑的 job 时发出去；否则只回一句提示，卡本身不动。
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
        .map(|task| (task.status.clone(), task.job_id.is_empty()));
    let Some((status, no_job)) = live else {
        ui.toast = "先选中任务".into();
        return;
    };
    if no_job || status != "running" {
        ui.toast = format!("该卡当前无运行中执行体（{status}），未投递");
        return;
    }
    let msg = crate::task_ops::continue_message(&task_id, "", &text);
    match net {
        Some(tx) if tx.try_send(msg).is_ok() => {
            ui.tasks.followup = None;
            ui.toast = format!("已追问任务 {task_id}：{text}");
        }
        _ => ui.toast = "追问没发出去，请检查连接".into(),
    }
}
