//! Ruminations 中的定时段，以及对话里的 `/cron` 命令。数据来自 hub 的 `ServerMsg::Crons`。

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tokio::sync::mpsc;

use rumi_core::protocol::{ClientMsg, CronAction, CronItem, CronRunItem, Scope, Task, RUMI};

use super::tasks::{set_page, Page};
use super::UiState;

/// 预约行只显示 24 小时内的下次运行。
pub(super) const BOOKING_WINDOW_MS: i64 = 24 * 3600 * 1000;
pub(super) const BOOKING_PREFIX: &str = "cron:";

#[derive(Default)]
pub(super) struct State {
    pub(super) items: Vec<CronItem>,
    pub(super) selected: Option<String>,
    /// 对话创建进行中（`/cron new`）。
    pub(super) wizard: Option<crate::integrations::cron::wizard::Wizard>,
    pub(super) offset: usize,
    pub(super) list: Rect,
    pub(super) list_max: usize,
    pub(super) detail: Rect,
    pub(super) detail_scroll: usize,
    pub(super) detail_max: usize,
    hits: Vec<(Rect, String)>,
}

impl State {
    pub(super) fn sync(&mut self, items: Vec<CronItem>) {
        self.items = items;
        self.items.sort_by(|a, b| {
            super::task_view::group(list_status(a))
                .cmp(&super::task_view::group(list_status(b)))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
        if self
            .selected
            .as_ref()
            .is_some_and(|id| !self.items.iter().any(|c| &c.id == id))
        {
            self.selected = None;
        }
        if self.selected.is_none() {
            self.selected = self.items.first().map(|c| c.id.clone());
        }
    }

    pub(super) fn name_of(&self, id: &str) -> Option<&str> {
        self.items
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.as_str())
    }

    fn current(&self) -> Option<&CronItem> {
        let id = self.selected.as_deref()?;
        self.items.iter().find(|c| c.id == id)
    }
}

fn hhmm(ms: i64) -> String {
    let ts = crate::ledger::format_ts(ms.max(0) as u64);
    ts
}

fn due_in(next_run: i64, now: i64) -> String {
    let mins = ((next_run - now).max(0) / 60_000).max(1);
    if mins < 60 {
        format!("{mins}min后")
    } else {
        format!("{}h后", (mins + 59) / 60)
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_start_matches('#')
        .trim()
        .to_string()
}

/// Tasks「待开始」里的只读预约行：启用中、24 小时内要跑的。
pub(super) fn bookings(items: &[CronItem], now: i64) -> Vec<Task> {
    items
        .iter()
        .filter(|c| {
            c.enabled
                && c.next_run > 0
                && c.next_run <= now + BOOKING_WINDOW_MS
                && c.next_run + 60_000 >= now
        })
        .map(|c| Task {
            id: format!("{BOOKING_PREFIX}{}", c.id),
            job_id: format!("{BOOKING_PREFIX}{}", c.id),
            jobs: Vec::new(),
            scope: Scope::Room,
            peer: None,
            from: String::new(),
            runner: if c.runner.is_empty() {
                RUMI.into()
            } else {
                c.runner.clone()
            },
            title: format!("{} · {}", due_in(c.next_run, now), c.name),
            execution_device: String::new(),
            context_bytes: None,
            status: "scheduled".into(),
            result: String::new(),
            created_ms: 0,
            updated_ms: c.next_run.max(0) as u64,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: "cron".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: format!(
                "定时任务「{}」{}，{} 开始；只读，Enter 查看定时",
                c.name,
                c.human,
                hhmm(c.next_run)
            ),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            delivery_result: String::new(),
            external_links: Vec::new(),
            cron: c.id.clone(),
            confirmation: None,
        })
        .collect()
}

pub(super) fn is_booking(id: &str) -> bool {
    id.starts_with(BOOKING_PREFIX)
}

/// 打开 Ruminations 并选中某条定时（空 = 只切到定时段）。
pub(super) fn open(ui: &mut UiState, id: Option<&str>) {
    set_page(ui, Page::Tasks);
    ui.tasks.focus = super::tasks::ListFocus::Cron;
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        ui.tasks.cron.selected = Some(id.to_string());
        ui.tasks.cron.detail_scroll = 0;
    }
}

fn status_text(c: &CronItem) -> String {
    if !c.enabled {
        if c.paused_reason.is_empty() {
            "已暂停".into()
        } else {
            format!("已暂停（{}）", c.paused_reason)
        }
    } else if c.runs.last().is_some_and(|r| r.status == "started") {
        "运行中".into()
    } else {
        "启用".into()
    }
}

fn status_style(c: &CronItem, palette: &crate::client::theme::Palette) -> Style {
    Style::default().fg(if !c.enabled {
        palette.gold
    } else {
        match c.runs.last().map(|r| r.status.as_str()) {
            Some("await_confirm") => palette.gold,
            Some("started") => palette.accent,
            _ => palette.online,
        }
    })
}

fn list_status(c: &CronItem) -> &'static str {
    if !c.enabled {
        "paused"
    } else {
        match c.runs.last().map(|r| r.status.as_str()) {
            Some("await_confirm") => "blocked",
            Some("started") => "running",
            _ => "scheduled",
        }
    }
}

fn run_rows(runs: &[CronRunItem]) -> Vec<(&CronRunItem, usize)> {
    let mut groups: Vec<(&CronRunItem, usize)> = Vec::new();
    for run in runs.iter().rev() {
        if let Some((latest, count)) = groups.last_mut() {
            if run.status == "no_change"
                && latest.status == "no_change"
                && latest.reason == run.reason
                && run.task_id.is_empty()
                && latest.task_id.is_empty()
                && matches!(run.trigger.as_str(), "schedule" | "catchup")
                && matches!(latest.trigger.as_str(), "schedule" | "catchup")
            {
                *count += 1;
                continue;
            }
        }
        groups.push((run, 1));
    }
    groups
}

fn run_label(status: &str) -> &str {
    match status {
        "ok" => "运行成功（历史）",
        "checked" => "已检查",
        "no_change" => "无变化",
        "progress" => "有推进",
        "blocked" => "受阻",
        "failed" => "失败",
        "started" => "运行中",
        "skipped" => "已跳过",
        "stopped" => "已停止",
        "await_confirm" => "待确认",
        _ => status,
    }
}

pub(super) fn list_row_count(items: &[CronItem]) -> usize {
    if items.is_empty() {
        return 0;
    }
    let statuses: Vec<_> = items.iter().map(list_status).collect();
    super::task_view::list_rows(&statuses).0.len()
}

fn append_markdown(
    out: &mut Vec<Line<'static>>,
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
) {
    for line in super::markdown::paint_markdown(ui, text, base, width.max(1)) {
        if line.spans.is_empty() {
            out.push(Line::default());
            continue;
        }
        for row in super::paint::wrap_spans_hanging(line.spans, width.max(1), line.hang) {
            out.push(Line::from(row));
        }
    }
}

fn append_markdown_indented(
    out: &mut Vec<Line<'static>>,
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
    indent: usize,
) {
    let inner = width.saturating_sub(indent).max(1);
    let pad = " ".repeat(indent);
    for line in super::markdown::paint_markdown(ui, text, base, inner) {
        if line.spans.is_empty() {
            out.push(Line::from(Span::raw(pad.clone())));
            continue;
        }
        for row in super::paint::wrap_spans_hanging(line.spans, inner, line.hang) {
            let mut spans = Vec::with_capacity(row.len() + 1);
            spans.push(Span::raw(pad.clone()));
            spans.extend(row);
            out.push(Line::from(spans));
        }
    }
}

pub(super) fn draw_list(frame: &mut Frame, ui: &mut UiState, area: Rect, focused: bool) {
    {
        let st = &mut ui.tasks.cron;
        st.list = area;
        st.hits.clear();
    }
    if area.is_empty() {
        ui.tasks.cron.list_max = 0;
        ui.tasks.cron.offset = 0;
        return;
    }
    if ui.tasks.cron.items.is_empty() {
        ui.tasks.cron.offset = 0;
        ui.tasks.cron.list_max = 0;
        frame.render_widget(
            Paragraph::new(super::tasks::empty_hint(ui, "暂无定时"))
                .style(Style::default().fg(ui.palette.dim)),
            area,
        );
        return;
    }
    let height = area.height as usize;
    let index = ui
        .tasks
        .cron
        .items
        .iter()
        .position(|c| Some(&c.id) == ui.tasks.cron.selected.as_ref())
        .unwrap_or(0);
    let statuses: Vec<_> = ui.tasks.cron.items.iter().map(list_status).collect();
    let (rows, at) = super::task_view::list_rows(&statuses);
    let selected_row = at.get(index).copied().unwrap_or(0);
    {
        let st = &mut ui.tasks.cron;
        if focused {
            if selected_row <= st.offset {
                st.offset = selected_row.saturating_sub(1);
            } else if selected_row >= st.offset + height {
                st.offset = (selected_row + 1).saturating_sub(height);
            }
        }
        st.list_max = rows.len().saturating_sub(height);
        st.offset = st.offset.min(st.list_max);
    }
    let offset = ui.tasks.cron.offset;
    let selected = ui.tasks.cron.selected.clone();
    let mut lines = Vec::new();
    for (i, row) in rows.iter().skip(offset).take(height).enumerate() {
        let row = if i == 0 {
            rows[..=offset]
                .iter()
                .rev()
                .find(|row| matches!(row, super::task_view::ListRow::Header(_)))
                .unwrap_or(row)
        } else {
            row
        };
        let c = match row {
            super::task_view::ListRow::Blank => {
                lines.push(Line::default());
                continue;
            }
            super::task_view::ListRow::Header(name) => {
                lines.push(Line::from(Span::styled(
                    format!("  {name}"),
                    Style::default().fg(ui.palette.dim),
                )));
                continue;
            }
            super::task_view::ListRow::Task(index) => &ui.tasks.cron.items[*index],
        };
        let is_selected = focused && selected.as_deref() == Some(c.id.as_str());
        let style = if is_selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(if c.enabled {
                ui.palette.mist
            } else {
                ui.palette.dim
            })
        };
        lines.push(Line::from(vec![
            Span::styled(if is_selected { "› " } else { "  " }, style),
            Span::styled(
                format!("{} ", super::task_view::list_glyph(list_status(c))),
                style.patch(status_style(c, &ui.palette)),
            ),
            Span::styled(first_line(&c.name), style),
            Span::styled(
                format!(" · {}", first_line(&c.human)),
                if is_selected {
                    style
                } else {
                    Style::default().fg(ui.palette.dim)
                },
            ),
        ]));
        ui.tasks.hits.push((
            Rect {
                y: area.y + i as u16,
                height: 1,
                ..area
            },
            super::tasks::Action::JumpCron(c.id.clone()),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: area.width.saturating_sub(super::paint::SCROLLBAR_RESERVE),
            ..area
        },
    );
    super::paint::scrollbar(frame, area, rows.len(), offset, &ui.palette);
}

pub(super) fn draw_detail(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    ui.tasks.cron.detail = area;
    ui.tasks.detail = area;
    if area.is_empty() {
        return;
    }
    let shell = super::detail::Shell::open(frame, area, true);
    let footer = shell.footer;
    use super::tasks::Action;
    // 只留定时专属动作：回对话走 tab（状态栏有提示）。
    let controls: &[(Action, &str)] = &[(Action::CronToggle, "停用/继续")];
    if ui.tasks.cron.items.is_empty() {
        super::detail::empty(
            frame,
            ui,
            shell.body,
            &super::tasks::empty_detail(ui, "暂无定时任务"),
        );
        if let Some(footer) = footer {
            super::detail::footer_controls(frame, ui, footer, controls);
        }
        return;
    }
    let Some(c) = ui.tasks.cron.current().cloned() else {
        super::detail::empty(frame, ui, shell.body, "未选择定时任务");
        if let Some(footer) = footer {
            super::detail::footer_controls(frame, ui, footer, controls);
        }
        return;
    };
    let detail_width = shell.body.width as usize;
    let head = Style::default()
        .fg(ui.palette.mist)
        .add_modifier(Modifier::BOLD);
    let meta = Style::default().fg(ui.palette.dim);
    let field = |label: &'static str, value: String| {
        Line::from(vec![
            Span::styled(label, Style::default().fg(ui.palette.mist)),
            Span::raw(value),
        ])
    };
    let mut run_hits: Vec<(usize, String)> = Vec::new();
    let mut out = vec![
        Line::from(Span::styled(c.name.clone(), head)),
        Line::from(Span::styled(
            format!("{} · {} · {}", c.human, c.expr, c.tz),
            meta,
        )),
        Line::from(vec![
            Span::styled("状态：", Style::default().fg(ui.palette.mist)),
            Span::styled(status_text(&c), status_style(&c, &ui.palette)),
        ]),
        field(
            "下次：",
            if c.enabled && c.next_run > 0 {
                hhmm(c.next_run)
            } else {
                "—".into()
            },
        ),
        Line::from(Span::styled(
            format!(
                "机器：{} · 执行：@{} · 创建：{}",
                c.machine, c.runner, c.owner
            ),
            meta,
        )),
    ];
    if c.dry_run {
        out.push(Line::from(Span::styled(
            "试跑模式",
            Style::default().fg(ui.palette.gold),
        )));
    }
    if c.fail_streak > 0 {
        out.push(Line::from(Span::styled(
            format!("连续失败：{}", c.fail_streak),
            Style::default().fg(ui.palette.err),
        )));
    }
    let mut link_hits: Vec<(usize, String)> = Vec::new();
    let linked = linked_task_ids(&c);
    if !linked.is_empty() {
        // 卡名：只给卡号认不出是哪件事，取名口径同通知行；查不到就回退卡号。
        let titles: Vec<Option<String>> = {
            let index = super::progress::TaskIndex::new(ui);
            linked
                .iter()
                .map(|id| index.card(id).map(|task| task.title.clone()))
                .collect()
        };
        out.push(Line::from(""));
        out.push(super::detail::section_header("链接", &ui.palette));
        for (task_id, title) in linked.iter().zip(&titles) {
            link_hits.push((out.len(), task_id.clone()));
            out.push(Line::from(Span::styled(
                link_row(title.as_deref(), task_id),
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::UNDERLINED),
            )));
        }
    }
    if !c.goal.is_empty() {
        out.push(Line::from(""));
        out.push(super::detail::section_header("目标", &ui.palette));
        append_markdown(
            &mut out,
            ui,
            &c.goal,
            Style::default().fg(ui.palette.mist),
            detail_width,
        );
    }
    if !c.steps.is_empty() {
        out.push(Line::from(""));
        out.push(super::detail::section_header("步骤", &ui.palette));
        out.extend(c.steps.iter().map(|s| Line::from(format!("  {s}"))));
    }
    if !c.runs.is_empty() {
        out.push(Line::from(""));
        out.push(super::detail::section_header("最近运行", &ui.palette));
        for (r, count) in run_rows(&c.runs) {
            if !r.task_id.is_empty() {
                run_hits.push((out.len(), r.task_id.clone()));
            }
            out.push(Line::from(Span::styled(
                format!(
                    "  {} {} {}{}{}",
                    hhmm(if r.fired_at > 0 { r.fired_at } else { r.due_at }),
                    r.trigger,
                    run_label(&r.status),
                    if count > 1 {
                        format!(" ×{count}")
                    } else {
                        String::new()
                    },
                    if r.task_id.is_empty() {
                        String::new()
                    } else {
                        format!(" #{}", r.task_id)
                    },
                ),
                match r.status.as_str() {
                    "failed" => Style::default().fg(ui.palette.err),
                    "await_confirm" | "skipped" | "blocked" => Style::default().fg(ui.palette.gold),
                    "progress" => Style::default().fg(ui.palette.online),
                    "started" => Style::default().fg(ui.palette.accent),
                    _ => meta,
                },
            )));
            if !r.reason.is_empty() {
                append_markdown_indented(
                    &mut out,
                    ui,
                    &r.reason,
                    Style::default().fg(ui.palette.mist),
                    detail_width,
                    4,
                );
            }
        }
    }
    let mut scroll = ui.tasks.cron.detail_scroll;
    let painted = shell.paint(frame, ui, &mut scroll, Vec::new(), out, None);
    ui.tasks.cron.detail_scroll = scroll;
    if let Some(footer) = footer {
        super::detail::footer_controls(frame, ui, footer, controls);
    }
    // 两个来源共用一个动作：「最近运行」带卡号的行与「链接」节的行都跳任务卡。
    for (row, task_id) in run_hits.into_iter().chain(link_hits) {
        let Some(&first) = painted.row_of.get(row) else {
            continue;
        };
        let view = painted.body.height as usize;
        if first < painted.start || first >= painted.start.saturating_add(view) {
            continue;
        }
        let _ = painted.content_length;
        let _ = painted.max_scroll;
        ui.tasks.hits.push((
            Rect {
                y: painted.body.y + (first - painted.start) as u16,
                height: 1,
                width: painted.body.width,
                ..painted.body
            },
            Action::JumpTask(task_id),
        ));
    }
}

pub(super) fn move_selection(ui: &mut UiState, delta: isize) {
    let st = &mut ui.tasks.cron;
    if st.items.is_empty() {
        st.selected = None;
        return;
    }
    let len = st.items.len() as isize;
    let cur = st
        .items
        .iter()
        .position(|c| Some(&c.id) == st.selected.as_ref())
        .unwrap_or(0) as isize;
    let next = ((cur + delta) % len + len) % len;
    st.selected = Some(st.items[next as usize].id.clone());
    st.detail_scroll = 0;
}

fn send(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, action: CronAction, target: &str) {
    if target.is_empty() {
        ui.toast = "用法：/cron pause|resume|run|dry|delete <名称或id>".into();
        return;
    }
    let c = if let Some(c) = ui.tasks.cron.items.iter().find(|c| c.id == target) {
        c
    } else {
        let mut matches = ui.tasks.cron.items.iter().filter(|c| c.name == target);
        let Some(c) = matches.next() else {
            ui.toast = format!("找不到定时任务「{target}」");
            return;
        };
        if matches.next().is_some() {
            ui.toast = "定时任务重名，请用 id 指定".into();
            return;
        }
        c
    };
    if c.owner != ui.name {
        ui.toast = "只能管理自己创建的定时任务".into();
        return;
    }
    let msg = ClientMsg::CronControl {
        id: c.id.clone(),
        action,
        from: None,
    };
    ui.toast = match net {
        Some(net) if net.try_send(msg).is_ok() => "已发送定时任务操作".into(),
        _ => "操作没发出去，请检查连接".into(),
    };
}

pub(super) fn toggle_key(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(c) = ui.tasks.cron.current() else {
        ui.toast = "没有选中的定时任务".into();
        return;
    };
    let action = if c.enabled {
        CronAction::Pause
    } else {
        CronAction::Resume
    };
    let id = c.id.clone();
    send(ui, net, action, &id);
}

/// 定时段按键（停用/继续、详情滚动）。返回 true = 已处理。
pub(super) fn key(ui: &mut UiState, code: crossterm::event::KeyCode) -> bool {
    use crossterm::event::KeyCode;
    match code {
        KeyCode::Up => move_selection(ui, -1),
        KeyCode::Down => move_selection(ui, 1),
        KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
            let st = &mut ui.tasks.cron;
            super::detail::scroll_key(&mut st.detail_scroll, st.detail_max, st.detail.height, code);
        }
        _ => return false,
    }
    true
}

/// 「链接」节的一行：有卡名就带名字，形态同通知行（`<卡名> · 卡 <卡号>`）；
/// 卡名取不到时回退成只带卡号，不许出现空行。超宽由 paint 折行，不另做截断。
fn link_row(title: Option<&str>, task_id: &str) -> String {
    match title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(title) => format!("› {title} · 卡 {task_id}"),
        None => format!("› 卡 {task_id}"),
    }
}

/// 「链接」节的关联卡：最近几次运行产生的卡，最新优先，同一个卡号只留一行。
fn linked_task_ids(c: &CronItem) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for r in c.runs.iter().rev() {
        if r.task_id.is_empty() || ids.contains(&r.task_id) {
            continue;
        }
        ids.push(r.task_id.clone());
    }
    ids
}

/// `/cron` 打开 Ruminations 的定时段；`new` / 回答走创建向导；控制命令按名称或 id 查找并校验 owner。
pub(super) fn command(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    use crate::integrations::cron::wizard::{Step, Wizard};
    let arg = arg.trim();
    if arg.is_empty() {
        open(ui, None);
        return;
    }
    let mut parts = arg.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    let action = match verb {
        "pause" => Some(CronAction::Pause),
        "resume" => Some(CronAction::Resume),
        "run" => Some(CronAction::Run),
        "dry" => Some(CronAction::Dry),
        "delete" => Some(CronAction::Delete),
        _ => None,
    };
    if let Some(action) = action {
        send(ui, net, action, rest);
        return;
    }
    let text = if verb == "new" {
        ui.tasks.cron.wizard = Some(Wizard::new());
        rest
    } else {
        arg
    };
    let Some(wizard) = ui.tasks.cron.wizard.as_mut() else {
        show_wizard_text(
            ui,
            "**定时任务命令**\n\n\
             - `/cron`：查看定时任务\n\
             - `/cron new 每天 3 点 做什么`：新建定时任务\n\
             - `/cron pause <名称或 ID>`：暂停\n\
             - `/cron resume <名称或 ID>`：恢复\n\
             - `/cron run <名称或 ID>`：立即运行\n\
             - `/cron dry <名称或 ID>`：试跑\n\
             - `/cron delete <名称或 ID>`：删除"
                .into(),
        );
        return;
    };
    // 本地模型可缺省：TUI 侧只走规则，抽不出就追问。
    let step = if text.is_empty() {
        wizard.feed("", None)
    } else {
        wizard.feed(text, None)
    };
    let say = match step {
        Step::Ask(_, q) => {
            prefill(ui);
            q
        }
        Step::Card(card) => {
            prefill(ui);
            card
        }
        Step::Cancelled => {
            ui.tasks.cron.wizard = None;
            "已取消新建定时任务".into()
        }
        Step::Save(def) => {
            ui.tasks.cron.wizard = None;
            let def = serde_json::to_string(&*def).unwrap_or_default();
            match net {
                Some(net)
                    if net
                        .try_send(ClientMsg::CronSave { def, from: None })
                        .is_ok() =>
                {
                    "正在创建…".into()
                }
                _ => "没连上 hub，定时任务没保存".into(),
            }
        }
    };
    show_wizard_text(ui, say);
}

fn show_wizard_text(ui: &mut UiState, text: String) {
    super::apply_server(
        ui,
        rumi_core::protocol::ServerMsg::Sys {
            text,
            ts: rumi_core::protocol::now_ms(),
            tag: String::new(),
            task_id: String::new(),
        },
    );
}

fn prefill(ui: &mut UiState) {
    ui.input = "/cron ".into();
    ui.cursor = ui.input.len();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::CronRunItem;

    fn run(task_id: &str) -> CronRunItem {
        CronRunItem {
            status: "ok".into(),
            trigger: "schedule".into(),
            task_id: task_id.into(),
            ..Default::default()
        }
    }

    fn item(runs: Vec<CronRunItem>) -> CronItem {
        CronItem {
            runs,
            ..Default::default()
        }
    }

    #[test]
    fn linked_cards_are_newest_first_and_unique() {
        let c = item(vec![run("t1"), run(""), run("t2"), run("t1")]);
        assert_eq!(
            linked_task_ids(&c),
            vec!["t1".to_string(), "t2".to_string()]
        );
    }

    #[test]
    fn no_task_id_means_no_link_rows() {
        assert!(linked_task_ids(&item(Vec::new())).is_empty());
        assert!(linked_task_ids(&item(vec![run("")])).is_empty());
    }

    /// 「链接」节整节文案：卡名优先、取不到回退卡号；改前只有 `› 卡 <卡号>`。
    #[test]
    fn link_section_shows_card_titles() {
        let c = item(vec![
            run("1a24bb48f84-7f"),
            run("1a24zzz-0"),
            run("1a24bb48f84-7f"),
        ]);
        let linked = linked_task_ids(&c);
        let titles = |id: &str| match id {
            "1a24bb48f84-7f" => Some("任务详情页：优先级、上下文移到顶部目标下方".to_string()),
            // 卡名是空白也当取不到，不许渲染成空行。
            "1a24zzz-0" => Some("   ".to_string()),
            _ => None,
        };
        let mut section = vec![String::new(), "链接".to_string()];
        section.extend(linked.iter().map(|id| link_row(titles(id).as_deref(), id)));
        assert_eq!(
            section,
            vec![
                String::new(),
                "链接".to_string(),
                "› 任务详情页：优先级、上下文移到顶部目标下方 · 卡 1a24bb48f84-7f".to_string(),
                "› 卡 1a24zzz-0".to_string(),
            ],
            "{section:?}"
        );
    }

    /// 卡名查不到时仍保住条目与卡号，点击靠行号登记的卡号不变。
    #[test]
    fn link_row_falls_back_to_card_id() {
        assert_eq!(link_row(None, "1a24abc-1"), "› 卡 1a24abc-1");
        assert_eq!(link_row(Some(""), "1a24abc-1"), "› 卡 1a24abc-1");
        assert_eq!(link_row(Some("  "), "1a24abc-1"), "› 卡 1a24abc-1");
        assert_eq!(
            link_row(Some(" 改名  "), "1a24abc-1"),
            "› 改名 · 卡 1a24abc-1"
        );
    }
}
