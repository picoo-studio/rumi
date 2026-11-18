//! 对话气泡：名字、时间、思考态、空态、正文里的 @。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::client::theme::Palette;
use crate::protocol::{hhmm, valid_name, Phase, RUMI, STOPPED};

use super::paint::{fit, pad_spans, push_side, span_width, wrap_spans, PROMPT};
use super::{lead_boundary, token_start, trail_boundary, visible, Bubble, Kind, UiState, View};

pub(super) const SPIN: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// 别人的气泡右缘停在屏宽的 8/10，右边留 2/10。
/// 普通连发在五分钟内算一段；rumi 按任务归属连接，不限轮次和时间。
/// 连发用连接线接上，不用拐角分隔。一段只在尾行留一个右拐角。
/// 没出话时不画正文，也不画拐角。没定稿时不出钟点。
/// 有话之后，钟点跟在文案后面。没定稿仍不画拐角。
/// 当前动作和转圈只在底部任务池指示展示，不进入会话记录。
/// 半截和中途替换都会被终稿盖掉，先露再盖就是闪。
/// 带时间的新段前面空一行。
/// 系统行为单行、灰字：进入、离开、改名、挂上卸下、授权、断线、收到消息；完成通知前置绿色 ✓。
/// 待决记录首行用黄色 ? 标记，续行保持原缩进。
/// 对话里的话不灰。跟 rumi 说的、rumi 说的，都是正常正文。
/// 名字（含 rumi-bot）可点。点了往输入框补 @名字，光标留在后面。
/// 一段定稿的尾巴有 ↩。点了把这段引用进输入框，不发送。
/// 报错还有 ⚠，点了丢给 rumi。三点菜单要点两次，这里不放。
const CLUSTER: u64 = 5 * 60 * 1000;
const AGENT_SEP: &str = " · ";

pub(super) struct AskMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub text: String,
}

pub(super) struct ReplyMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub text: String,
}

pub(super) struct NameMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub name: String,
}

struct NameChip {
    name: String,
    at: usize,
    w: usize,
}

const ASK: &str = "⚠";
const REPLY: &str = "↩";

pub(super) fn lines(
    ui: &UiState,
    width: u16,
) -> (
    Vec<Line<'static>>,
    Vec<AskMark>,
    Vec<ReplyMark>,
    Vec<NameMark>,
) {
    let cols = width as usize;
    let mut lines = Vec::new();
    let mut marks = Vec::new();
    let mut replies = Vec::new();
    let mut names = Vec::new();
    let latest = super::activity::latest_dialogue(ui);
    let shown: Vec<&Bubble> = ui
        .bubbles
        .iter()
        .filter(|b| {
            visible(b, ui)
                && !super::progress::quiet(ui, b)
                && super::activity::show_process(ui, b, latest)
        })
        .collect();
    let topics: Vec<_> = shown.iter().map(|b| task_topic(ui, b)).collect();
    let mut links = vec![(false, false); shown.len()];
    let mut last = std::collections::HashMap::new();
    for (index, topic) in topics.iter().enumerate() {
        if let Some(topic) = topic {
            if let Some(previous) = last.insert(*topic, index) {
                links[index].0 = true;
                links[previous].1 = true;
            }
        }
    }
    let mut i = 0;
    let mut prev_record = false;
    while i < shown.len() {
        if is_record(shown[i]) {
            if !lines.is_empty() && !prev_record {
                lines.push(Line::from(""));
            }
            push_record(&mut lines, ui, shown[i], cols, false);
            prev_record = true;
            i += 1;
            continue;
        }
        prev_record = false;
        let mut j = i + 1;
        while j < shown.len()
            && match (topics[j - 1], topics[j]) {
                (Some(a), Some(b)) => a == b,
                _ => {
                    !crate::protocol::is_rumi(&shown[j - 1].from)
                        && !crate::protocol::is_rumi(&shown[j].from)
                        && same_turn(shown[j - 1], shown[j])
                }
            }
        {
            j += 1;
        }
        let mine = shown[i].kind == Kind::Human && shown[i].from == ui.name;
        let cap = if mine {
            bubble_cap(cols)
        } else {
            peer_cap(cols)
        };
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        let group = &shown[i..j];
        push_bubble(
            &mut lines,
            &mut marks,
            &mut replies,
            &mut names,
            ui,
            group,
            cols,
            cap,
            mine,
            (links[i].0, links[j - 1].1),
        );
        i = j;
    }
    // Sys/Hist::Sys 没有任务标识；待确认记录直接取任务快照，不从通知正文反推状态。
    for task in ui.tasks.records() {
        let Some(confirmation) = task.confirmation.as_ref().filter(|confirmation| {
            task.status == "blocked" && confirmation.answer.is_none() && !confirmation.withdrawn
        }) else {
            continue;
        };
        let bubble = Bubble {
            job_id: Some(task.job_id.clone()),
            scope: task.scope,
            peer: task.peer.clone(),
            kind: Kind::Sys,
            from: task.runner.clone(),
            text: confirmation.question.prompt.clone(),
            status: String::new(),
            phase: Phase::Blocked,
            ts: task.updated_ms,
        };
        if visible(&bubble, ui) {
            if !lines.is_empty() && !prev_record {
                lines.push(Line::from(""));
            }
            push_record(&mut lines, ui, &bubble, cols, true);
            prev_record = true;
        }
    }
    if lines.is_empty() {
        let empty = match &ui.view {
            View::Room => "  还没有话。回车发送，@名字 问对方。",
            View::Dm(_) => "  还没有私信。",
        };
        lines.push(Line::from(Span::styled(
            empty,
            Style::default().fg(ui.palette.dim),
        )));
    }
    (lines, marks, replies, names)
}

fn task_topic<'a>(ui: &'a UiState, b: &Bubble) -> Option<&'a str> {
    if b.kind == Kind::Human || !crate::protocol::is_rumi(&b.from) || is_record(b) {
        return None;
    }
    bubble_task(ui, b).map(|task| task.id.as_str())
}

fn bubble_task<'a>(ui: &'a UiState, b: &Bubble) -> Option<&'a crate::protocol::Task> {
    let job = b.job_id.as_deref().filter(|job| !job.is_empty())?;
    ui.tasks.records().iter().find(|task| {
        !task.id.is_empty()
            && task.scope == b.scope
            && task.peer == b.peer
            && (task.id == job || task.job_id == job || task.jobs.iter().any(|id| id == job))
    })
}

fn same_turn(a: &Bubble, b: &Bubble) -> bool {
    if is_record(a) || is_record(b) {
        return false;
    }
    a.from == b.from
        && a.kind == b.kind
        && (a.kind != Kind::Copilot || a.job_id == b.job_id)
        && a.scope == b.scope
        && a.peer == b.peer
        && a.ts.abs_diff(b.ts) <= CLUSTER
}

/// 系统行为不进气泡。对话，包括存在 Sys 里的 rumi 回话，仍是气泡。
fn is_record(b: &Bubble) -> bool {
    b.kind == Kind::Sys && (b.phase == Phase::Accepted || system_action(&b.text))
}

/// `{name} 进入` / `{name} 离开` / `{name} 离开: …`，以及改名、挂上卸下、授权、断线、收到消息。
/// 跟 rumi 对话的原话不是。
fn system_action(text: &str) -> bool {
    let t = text.trim();
    if presence_tail(t) {
        return true;
    }
    if t.strip_prefix("从 ")
        .and_then(|s| s.split_once(" 收到："))
        .is_some_and(|(source, _)| crate::protocol::valid_source(source))
    {
        return true;
    }
    t.contains(" 改名为 ")
        || t.ends_with(" 已卸下")
        || t.contains(" 挂上 ")
        || t.starts_with("已授权 ")
        || t.starts_with("已收回 ")
        || t == "rumi 的工作空间不在线"
        || t.starts_with("连接断了")
        || t.starts_with("断线任务")
        || t.starts_with("已重连")
        || t.contains("两段都在跑，这句先排队")
}

fn presence_tail(text: &str) -> bool {
    let Some((name, tail)) = text.split_once(' ') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let verb = tail.split('（').next().unwrap_or(tail);
    verb == "进入" || verb == "离开" || verb.starts_with("离开:")
}

fn push_record(
    lines: &mut Vec<Line<'static>>,
    ui: &UiState,
    b: &Bubble,
    cols: usize,
    pending: bool,
) {
    let style = Style::default().fg(ui.palette.dim);
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = cols.saturating_sub(indent).max(1);
    let text = format!("{}  {}", b.text.trim(), hhmm(b.ts));
    for (index, row) in wrap_spans(vec![Span::styled(text, style)], wrap_w)
        .into_iter()
        .enumerate()
    {
        let mut spans = Vec::new();
        if index == 0 && b.phase == Phase::Accepted {
            spans.push(Span::styled("✓ ", Style::default().fg(ui.palette.online)));
        } else if index == 0 && pending {
            spans.push(Span::styled("? ", Style::default().fg(ui.palette.gold)));
        } else if indent > 0 {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        spans.extend(row);
        push_side(lines, spans, cols, false);
    }
}

/// 系统消息和后来的历史插在整段执行前面，保留会话顺序。
pub(super) fn insert_at_before_live(
    bubbles: &[Bubble],
    scope: crate::protocol::Scope,
) -> Option<usize> {
    let live = bubbles
        .iter()
        .position(|b| b.scope == scope && matches!(b.phase, Phase::Thinking | Phase::Streaming))?;
    let mut at = live;
    while at > 0 && same_turn(&bubbles[at - 1], &bubbles[live]) {
        at -= 1;
    }
    Some(at)
}

fn bubble_cap(cols: usize) -> usize {
    let max = cols.max(1);
    (cols * 2 / 3).clamp(1, max)
}

fn peer_cap(cols: usize) -> usize {
    (cols.saturating_mul(8) / 10).clamp(1, cols.max(1))
}

fn push_bubble(
    lines: &mut Vec<Line<'static>>,
    marks: &mut Vec<AskMark>,
    replies: &mut Vec<ReplyMark>,
    names: &mut Vec<NameMark>,
    ui: &UiState,
    group: &[&Bubble],
    cols: usize,
    cap: usize,
    mine: bool,
    linked: (bool, bool),
) {
    let Some(head) = group.first().copied() else {
        return;
    };
    let color = speaker_color(&ui.palette);
    let own = head.from == ui.name;
    let name = if crate::protocol::is_rumi(&head.from) {
        RUMI.to_string()
    } else if head.kind == Kind::Copilot && own {
        "copilot".into()
    } else if head.kind == Kind::Copilot {
        format!("{}{AGENT_SEP}copilot", head.from)
    } else if own {
        String::new()
    } else {
        head.from.clone()
    };
    let open = group.iter().any(|b| !speech_settled(b.phase));
    let spoken = group
        .iter()
        .rev()
        .find(|b| speech_settled(b.phase) && !b.text.trim().is_empty());
    let parked = open && spoken.is_some();
    let spoken_ts = spoken.map(|b| b.ts).unwrap_or(head.ts);
    let beat = if open { String::new() } else { hhmm(head.ts) };
    let reserve = if beat.is_empty() { 0 } else { 8 };
    let shown = if name.is_empty() {
        String::new()
    } else {
        fit(&name, cap.saturating_sub(reserve).max(1))
    };
    let chips = name_chips(&name, &shown);
    let mut meta = Vec::new();
    if !shown.is_empty() {
        meta.push(Span::styled(
            shown,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    if !beat.is_empty() {
        let beat = if meta.is_empty() {
            beat
        } else {
            format!("  {beat}")
        };
        let beat_style = Style::default().fg(ui.palette.dim);
        meta.push(Span::styled(beat, beat_style));
    }
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = if mine {
        cap.saturating_sub(2).max(1)
    } else {
        let edge = cap.min(cols).max(indent + 3);
        // 正文对齐输入。尾行拐角比最长行再右一格，仍停在 8/10 内。
        edge.saturating_sub(indent + 2)
            .max(1)
            .min(cols.saturating_sub(indent + 1).max(1))
    };
    let mut parts = Vec::new();
    for b in group {
        // 没定稿不画正文。半截、Replace 都会被终稿盖掉，先露再盖就是闪。
        if !speech_settled(b.phase) {
            continue;
        }
        let body = if b.kind == Kind::Human {
            super::attachments::display(&b.text, 0).0
        } else if b.phase == Phase::Error && b.text == STOPPED {
            if let Some(task) = bubble_task(ui, b) {
                let title = crate::agent::copilot::one_line(&task.title);
                format!("{STOPPED} · {title} [{}]", task.id)
            } else if let Some(job) = b.job_id.as_deref().filter(|job| !job.is_empty()) {
                format!("{STOPPED} [{job}]")
            } else {
                b.text.clone()
            }
        } else {
            b.text.clone()
        };
        let style = if b.phase == Phase::Error {
            Style::default().fg(ui.palette.err)
        } else {
            Style::default().fg(ui.palette.self_corner)
        };
        let part = paint_body(ui, &body, style, wrap_w);
        // 折行后按这一条里最长的一行，不按最后一行。
        let width = part.iter().map(|r| span_width(r)).max().unwrap_or(0);
        let ask = ask_for(b);
        parts.push((part, width, ask));
    }
    let quote = reply_quote(group);
    let meta_w = span_width(&meta);
    const GAP: usize = 2;
    if mine {
        let max_body = parts.iter().map(|(_, w, _)| *w).max().unwrap_or(0);
        let header_block = GAP + meta_w.max(max_body);
        let mut head_spans = Vec::new();
        let lead = header_block.saturating_sub(meta_w);
        if lead > 0 {
            head_spans.push(Span::raw(" ".repeat(lead)));
        }
        head_spans.extend(meta);
        push_side(lines, head_spans, cols, true);
        let last = parts.len().saturating_sub(1);
        for (i, (rows, width, ask)) in parts.into_iter().enumerate() {
            let block = GAP + width;
            for row in rows {
                let mut spans = vec![Span::raw(" ".repeat(GAP))];
                spans.extend(row);
                pad_spans(&mut spans, block);
                push_side(lines, spans, cols, true);
            }
            let mut tail = vec![Span::styled(
                "╰",
                Style::default().fg(ui.palette.self_corner),
            )];
            let reply = if i == last { quote.clone() } else { None };
            let fitted = icons_that_fit(tail_icons(ui, reply, ask), block.saturating_sub(1));
            let mut off = 1usize;
            let mut placed = Vec::new();
            for icon in &fitted {
                let w = icon_width(icon);
                tail.push(Span::raw(" "));
                tail.push(icon_span(icon));
                off += 1;
                placed.push((off, icon.clone()));
                off += w;
            }
            pad_spans(&mut tail, block);
            push_side(lines, tail, cols, true);
            let origin = cols.saturating_sub(block);
            for (glyph_off, icon) in placed {
                note_icon(marks, replies, lines, origin + glyph_off, &icon);
            }
        }
    } else {
        let mut head_line = Vec::new();
        let name_at = indent.saturating_sub(1);
        if name_at > 0 {
            head_line.push(Span::raw(" ".repeat(name_at)));
        }
        head_line.extend(meta);
        push_side(lines, head_line, cols, false);
        remember_names(names, lines, name_at, &chips);
        let merged = parts.len() > 1 || linked.0 || linked.1;
        let last_i = parts.len().saturating_sub(1);
        let settled = group.last().is_some_and(|b| speech_settled(b.phase));
        for (i, (rows, width, ask)) in parts.into_iter().enumerate() {
            let end = i == last_i;
            let n = rows.len();
            let mut rows = rows;
            let last_row = rows.pop();
            for (r, row) in rows.into_iter().enumerate() {
                let mut spans = peer_lead(indent, link_glyph(merged, end && !linked.1, r), color);
                spans.extend(row);
                push_side(lines, spans, cols, false);
            }
            let r = n.saturating_sub(1);
            if end {
                if let Some(row) = last_row {
                    let mut spans = peer_lead(indent, link_glyph(merged, !linked.1, r), color);
                    spans.extend(row);
                    if parked {
                        spans.push(Span::raw("  ".to_string()));
                        spans.push(Span::styled(
                            hhmm(spoken_ts),
                            Style::default().fg(ui.palette.dim),
                        ));
                    }
                    push_side(lines, spans, cols, false);
                }
                if parked || !settled {
                    continue;
                }
                let at = indent + width + 1;
                let mut tail = peer_lead(indent, linked.1.then_some("│"), color);
                pad_spans(&mut tail, at);
                tail.push(Span::styled("╯", Style::default().fg(color)));
                let icons = tail_icons(ui, quote.clone(), ask);
                let mut col = at + 2;
                let mut placed = Vec::new();
                for icon in &icons {
                    let w = icon_width(icon);
                    if col + w > cols {
                        break;
                    }
                    tail.push(Span::raw(" "));
                    tail.push(icon_span(icon));
                    placed.push((col, icon.clone()));
                    col += 1 + w;
                }
                push_side(lines, tail, cols, false);
                for (col, icon) in placed {
                    note_icon(marks, replies, lines, col, &icon);
                }
                continue;
            }
            let Some(row) = last_row else {
                continue;
            };
            let mut spans = peer_lead(indent, link_glyph(merged, false, r), color);
            spans.extend(row);
            let Some(text) = ask else {
                push_side(lines, spans, cols, false);
                continue;
            };
            let ask_w = UnicodeWidthStr::width(ASK);
            let at = span_width(&spans) + 1;
            if at + ask_w <= cols {
                spans.push(Span::raw(" "));
                spans.push(ask_button(ui));
                push_side(lines, spans, cols, false);
                remember(marks, lines, at, ask_w, text);
            } else {
                push_side(lines, spans, cols, false);
                if indent + ask_w <= cols {
                    let mut tail = peer_lead(indent, Some("│"), color);
                    tail.push(ask_button(ui));
                    push_side(lines, tail, cols, false);
                    remember(marks, lines, indent, ask_w, text);
                }
            }
        }
    }
}

fn speech_settled(phase: Phase) -> bool {
    matches!(phase, Phase::Done | Phase::Error)
}

pub(super) fn link_glyph(merged: bool, end: bool, row: usize) -> Option<&'static str> {
    if !merged {
        None
    } else if !end {
        Some("│")
    } else if row == 0 {
        Some("└")
    } else {
        None
    }
}

pub(super) fn peer_lead(
    indent: usize,
    glyph: Option<&'static str>,
    color: Color,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Some(glyph) = glyph {
        spans.push(Span::styled(glyph, Style::default().fg(color)));
        let gap = indent.saturating_sub(UnicodeWidthStr::width(glyph));
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
    } else if indent > 0 {
        spans.push(Span::raw(" ".repeat(indent)));
    }
    spans
}

fn ask_button(ui: &UiState) -> Span<'static> {
    icon_span(&TailIcon {
        glyph: ASK,
        style: Style::default()
            .fg(ui.palette.err)
            .add_modifier(Modifier::BOLD),
        ask: true,
        text: String::new(),
    })
}

#[derive(Clone)]
struct TailIcon {
    glyph: &'static str,
    style: Style,
    ask: bool,
    text: String,
}

fn tail_icons(ui: &UiState, reply: Option<String>, ask: Option<String>) -> Vec<TailIcon> {
    let mut icons = Vec::new();
    if let Some(text) = reply {
        icons.push(TailIcon {
            glyph: REPLY,
            style: Style::default().fg(ui.palette.reply),
            ask: false,
            text,
        });
    }
    if let Some(text) = ask {
        icons.push(TailIcon {
            glyph: ASK,
            style: Style::default()
                .fg(ui.palette.err)
                .add_modifier(Modifier::BOLD),
            ask: true,
            text,
        });
    }
    icons
}

fn icons_that_fit(icons: Vec<TailIcon>, room: usize) -> Vec<TailIcon> {
    let need: usize = icons.iter().map(|i| 1 + icon_width(i)).sum();
    if need <= room {
        return icons;
    }
    if let Some(ask) = icons.iter().find(|i| i.ask) {
        if 1 + icon_width(ask) <= room {
            return vec![ask.clone()];
        }
    }
    icons
        .into_iter()
        .find(|i| 1 + icon_width(i) <= room)
        .into_iter()
        .collect()
}

fn icon_span(icon: &TailIcon) -> Span<'static> {
    Span::styled(icon.glyph, icon.style)
}

fn icon_width(icon: &TailIcon) -> usize {
    UnicodeWidthStr::width(icon.glyph).max(1)
}

fn note_icon(
    marks: &mut Vec<AskMark>,
    replies: &mut Vec<ReplyMark>,
    lines: &[Line],
    col: usize,
    icon: &TailIcon,
) {
    let w = icon_width(icon);
    // 图标前那格空格也算热区，目标和原来的「问」一样宽。
    let (col, w) = if col > 0 { (col - 1, w + 1) } else { (col, w) };
    if icon.ask {
        remember(marks, lines, col, w, icon.text.clone());
    } else {
        remember_reply(replies, lines, col, w, icon.text.clone());
    }
}

fn remember(marks: &mut Vec<AskMark>, lines: &[Line], col: usize, w: usize, text: String) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    marks.push(AskMark {
        line,
        col: col as u16,
        w: w as u16,
        text,
    });
}

fn remember_reply(marks: &mut Vec<ReplyMark>, lines: &[Line], col: usize, w: usize, text: String) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    marks.push(ReplyMark {
        line,
        col: col as u16,
        w: w as u16,
        text,
    });
}

fn remember_names(marks: &mut Vec<NameMark>, lines: &[Line], origin: usize, chips: &[NameChip]) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    for chip in chips {
        if chip.w == 0 || chip.name.is_empty() {
            continue;
        }
        marks.push(NameMark {
            line,
            col: (origin + chip.at) as u16,
            w: chip.w as u16,
            name: chip.name.clone(),
        });
    }
}

/// 整段名字一个热区。`名字 · copilot` 拆成两个，点谁补谁。裁切掉的不单独成区。
fn name_chips(label: &str, shown: &str) -> Vec<NameChip> {
    if shown.is_empty() {
        return Vec::new();
    }
    let Some((person, agent)) = label.split_once(AGENT_SEP) else {
        return vec![NameChip {
            name: label.to_string(),
            at: 0,
            w: UnicodeWidthStr::width(shown),
        }];
    };
    let mut chips = Vec::new();
    let person_w = UnicodeWidthStr::width(person);
    if shown.starts_with(person) {
        if person_w > 0 {
            chips.push(NameChip {
                name: person.to_string(),
                at: 0,
                w: person_w,
            });
        }
        let rest = &shown[person.len()..];
        if let Some(agent_shown) = rest.strip_prefix(AGENT_SEP) {
            if agent_shown.starts_with(agent) {
                chips.push(NameChip {
                    name: agent.to_string(),
                    at: person_w + UnicodeWidthStr::width(AGENT_SEP),
                    w: UnicodeWidthStr::width(agent),
                });
            }
        }
    } else if person.starts_with(shown.trim_end_matches('…')) {
        chips.push(NameChip {
            name: person.to_string(),
            at: 0,
            w: UnicodeWidthStr::width(shown),
        });
    }
    chips
}

fn ask_for(b: &Bubble) -> Option<String> {
    if !technical_error(b.phase, &b.text) {
        return None;
    }
    Some(handoff_text(&b.from, &b.text))
}

fn reply_quote(group: &[&Bubble]) -> Option<String> {
    let mut bits = Vec::new();
    for b in group {
        if !speech_settled(b.phase) {
            continue;
        }
        let line = b.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() || line == STOPPED {
            continue;
        }
        bits.push(line);
    }
    if bits.is_empty() {
        return None;
    }
    let from = quote_name(group[0]);
    let body = bits.join(" · ");
    Some(if from.is_empty() {
        format!("{REPLY} {body}")
    } else {
        format!("{REPLY} {from}：{body}")
    })
}

fn quote_name(b: &Bubble) -> String {
    if b.kind == Kind::Sys || crate::protocol::is_rumi(&b.from) {
        return RUMI.to_string();
    }
    if b.kind == Kind::Copilot {
        return if b.from.is_empty() {
            "copilot".into()
        } else {
            format!("{}{AGENT_SEP}copilot", b.from)
        };
    }
    b.from.clone()
}

fn technical_error(phase: Phase, text: &str) -> bool {
    if matches!(
        phase,
        Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
    ) {
        return false;
    }
    let t = text.trim();
    if t.is_empty() || t == STOPPED {
        return false;
    }
    if phase == Phase::Error {
        return true;
    }
    text.lines().any(error_line)
}

fn handoff_text(from: &str, text: &str) -> String {
    let excerpt = error_excerpt(text);
    if from.is_empty() {
        format!("这个报错帮我看一下：\n{excerpt}")
    } else {
        format!("这个报错帮我看一下（{from}）：\n{excerpt}")
    }
}

fn error_excerpt(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|l| error_line(l)).unwrap_or(0);
    let mut out = String::new();
    for line in lines.iter().skip(start).take(12) {
        let line = line.trim_end();
        if !out.is_empty() && out.len() + line.len() > 600 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        if out.len() >= 600 {
            break;
        }
    }
    if out.is_empty() {
        text.trim().chars().take(600).collect()
    } else {
        out
    }
}

fn error_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("error[")
        || t.contains("error[E")
        || lower.starts_with("fatal:")
        || lower.starts_with("panic:")
        || t.contains("panicked at")
        || (t.starts_with("thread '") && t.contains("panicked"))
        || lower.starts_with("traceback")
        || lower.starts_with("exception:")
        || lower.starts_with("exception in thread")
        || t.starts_with("npm ERR!")
        || lower.contains("syntaxerror:")
        || lower.contains("typeerror:")
        || lower.contains("referenceerror:")
}

fn speaker_color(palette: &Palette) -> Color {
    palette.mention
}

fn paint_body(ui: &UiState, text: &str, base: Style, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            rows.push(vec![Span::styled(String::new(), base)]);
            continue;
        }
        let line_style = if para.starts_with("↩ ") {
            Style::default().fg(ui.palette.dim)
        } else {
            base
        };
        rows.extend(wrap_spans(paint_mentions(ui, para, line_style), width));
    }
    if rows.is_empty() {
        rows.push(vec![Span::styled(String::new(), base)]);
    }
    rows
}

fn paint_mentions(ui: &UiState, text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut i = 0;
    let mut plain = 0;
    while i < text.len() {
        if text.as_bytes()[i] == b'@' && lead_boundary(text, i) {
            if let Some((end, color)) = mention_at(ui, text, i) {
                if plain < i {
                    spans.push(Span::styled(text[plain..i].to_string(), base));
                }
                spans.push(Span::styled(
                    text[i..end].to_string(),
                    Style::default().fg(color),
                ));
                i = end;
                plain = end;
                continue;
            }
        }
        i += text[i..].chars().next().unwrap().len_utf8();
    }
    if plain < text.len() {
        spans.push(Span::styled(text[plain..].to_string(), base));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn mention_at(ui: &UiState, text: &str, at: usize) -> Option<(usize, Color)> {
    let after = &text[at + 1..];
    if after.is_empty() {
        return None;
    }
    let mut names = Vec::with_capacity(ui.peers.len() + 3);
    names.push("copilot".to_string());
    names.push("rumi".to_string());
    names.push(RUMI.to_string());
    if !ui.name.is_empty() {
        names.push(ui.name.clone());
    }
    names.extend(ui.peers.iter().cloned());
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();
    if let Some(name) = names.iter().find(|n| {
        !n.is_empty() && after.starts_with(n.as_str()) && trail_boundary(text, at + 1 + n.len())
    }) {
        return Some((at + 1 + name.len(), speaker_color(&ui.palette)));
    }
    if !token_start(text, at) {
        return None;
    }
    let raw = after.split(char::is_whitespace).next().unwrap_or("");
    let token = raw.trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
    if token.is_empty() || token.contains('/') || token.contains('@') {
        return None;
    }
    if !crate::protocol::is_rumi(token) && !valid_name(token) {
        return None;
    }
    Some((at + 1 + token.len(), speaker_color(&ui.palette)))
}

pub(super) fn working_line(ui: &UiState, status: &str) -> String {
    let text = status
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("接下来："))
        .unwrap_or("")
        .trim()
        .trim_start_matches("当前：");
    let text = if text.is_empty() {
        "正在思考中"
    } else {
        text
    };
    let spin = SPIN[ui.spin % SPIN.len()];
    format!("{spin} {text}")
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Style};
    use ratatui::Terminal;
    use unicode_width::UnicodeWidthStr;

    use super::super::frame::draw;
    use super::super::paint::PROMPT;
    use super::super::tests::{
        assert_static_transcript, cell_at, cell_x, cell_y, fg_at, first_glyph, frame_text,
        running_pool, sample,
    };
    use super::super::{apply_hist, apply_server, Bubble, Kind};
    use super::{name_chips, paint_mentions, presence_tail, system_action, CLUSTER};
    use crate::protocol::{dispatch_notice, hhmm, Hist, Phase, Scope, ServerMsg, RUMI, STOPPED};

    fn presence(text: &str, ts: u64) -> Bubble {
        Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: text.into(),
            status: String::new(),
            phase: Phase::Done,
            ts,
        }
    }

    #[test]
    fn image_tags_format_live_and_replayed_messages_without_changing_references() {
        let raw = "看 /tmp/a.png 和 '/tmp/中文 名称.jpg'\n/tmp/my images/截图.png 谢谢";
        for replay in [false, true] {
            for from in ["alice", "bob"] {
                for scope in [Scope::Room, Scope::Dm] {
                    let mut ui = sample();
                    ui.bubbles.clear();
                    if scope == Scope::Dm {
                        ui.view = super::super::View::Dm("bob".into());
                    }
                    let to = (scope == Scope::Dm)
                        .then(|| if from == "alice" { "bob" } else { "alice" }.to_string());
                    if replay {
                        apply_hist(
                            &mut ui,
                            Hist::Msg {
                                id: "image".into(),
                                scope,
                                from: from.into(),
                                to,
                                text: raw.into(),
                                ts: 1_700_000_000_000,
                            },
                        );
                    } else {
                        apply_server(
                            &mut ui,
                            ServerMsg::Msg {
                                id: "image".into(),
                                scope,
                                from: from.into(),
                                to,
                                text: raw.into(),
                                ts: 1_700_000_000_000,
                            },
                        );
                    }
                    let (rows, _, replies, _) = super::lines(&ui, 120);
                    let shown = rows
                        .iter()
                        .map(|row| row.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    for label in ["[📷 a.png]", "[📷 中文 名称.jpg]", "[📷 截图.png]"] {
                        assert!(shown.contains(label), "{shown}");
                    }
                    assert!(!shown.contains("/tmp/"), "{shown}");
                    assert!(shown.contains("谢谢"), "{shown}");
                    assert_eq!(ui.bubbles[0].text, raw);
                    assert_eq!(replies.len(), 1);
                    assert!(replies[0].text.contains("'/tmp/中文 名称.jpg'"));
                    assert!(replies[0].text.contains("/tmp/my images/截图.png"));
                }
            }
        }
    }

    #[test]
    fn adjacent_image_references_render_in_live_and_history_bubbles() {
        for raw in [
            "\"/tmp/a.png\"\"/tmp/b.png\"",
            "'/tmp/a.png'/tmp/b.png",
            "/tmp/a.png /tmp/b.png",
            "/tmp/a.png\n/tmp/b.png",
        ] {
            for replay in [false, true] {
                let mut ui = sample();
                ui.bubbles.clear();
                if replay {
                    apply_hist(
                        &mut ui,
                        Hist::Msg {
                            id: "adjacent-images".into(),
                            scope: Scope::Room,
                            from: "alice".into(),
                            to: None,
                            text: raw.into(),
                            ts: 1_700_000_000_000,
                        },
                    );
                } else {
                    apply_server(
                        &mut ui,
                        ServerMsg::Msg {
                            id: "adjacent-images".into(),
                            scope: Scope::Room,
                            from: "alice".into(),
                            to: None,
                            text: raw.into(),
                            ts: 1_700_000_000_000,
                        },
                    );
                }
                for cols in [120, 24] {
                    let mut term = Terminal::new(TestBackend::new(cols, 24)).unwrap();
                    term.draw(|frame| draw(frame, &mut ui)).unwrap();
                    let shown = frame_text(&term);
                    let compact: String = shown.chars().filter(|ch| !ch.is_whitespace()).collect();
                    assert_eq!(compact.matches("[📷").count(), 2, "{raw}: {shown}");
                    assert!(compact.contains("[📷a.png][📷b.png]"), "{shown}");
                    assert!(!shown.contains("/tmp"), "{shown}");
                }
                assert_eq!(ui.bubbles[0].text, raw);
            }
        }
    }

    #[test]
    fn image_tags_wrap_in_narrow_bubbles_without_clipping() {
        for from in ["alice", "bob"] {
            let mut ui = sample();
            ui.bubbles.clear();
            apply_server(
                &mut ui,
                ServerMsg::Msg {
                    id: "image".into(),
                    scope: Scope::Room,
                    from: from.into(),
                    to: None,
                    text: "'/tmp/中文 名称.png' /tmp/b.jpg".into(),
                    ts: 1_700_000_000_000,
                },
            );
            let (rows, _, _, _) = super::lines(&ui, 24);
            assert!(rows.iter().all(|row| row.width() <= 24));
            let body = rows[1..rows.len() - 1]
                .iter()
                .flat_map(|row| row.spans.iter())
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .replace(' ', "");
            assert_eq!(body, "[📷中文名称.png][📷b.jpg]");
            let mut term = Terminal::new(TestBackend::new(24, 20)).unwrap();
            term.draw(|frame| draw(frame, &mut ui)).unwrap();
            let shown = frame_text(&term);
            assert!(!shown.contains("/tmp/"), "{shown}");
            let compact: String = shown.chars().filter(|ch| !ch.is_whitespace()).collect();
            assert!(compact.contains("[📷中文名称.png][📷b.jpg]"), "{shown}");
        }
    }

    #[test]
    fn image_tags_leave_ordinary_messages_and_assistant_paths_unchanged() {
        for (kind, raw) in [
            (
                Kind::Human,
                "普通文本 @bob\nhttps://example.com/a.png /tmp/readme.txt",
            ),
            (Kind::Human, "[图片 ×2]"),
            (Kind::Copilot, "路径 /tmp/a.png"),
            (Kind::Sys, "请检查 /tmp/a.png"),
        ] {
            let mut ui = sample();
            let mut bubble = ui.bubbles[0].clone();
            bubble.kind = kind;
            bubble.from = "bob".into();
            bubble.text = raw.into();
            bubble.phase = Phase::Done;
            ui.bubbles = vec![bubble];
            let (rows, _, _, _) = super::lines(&ui, 160);
            let shown = rows
                .iter()
                .map(|row| row.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            for line in raw.lines() {
                assert!(shown.contains(line), "{shown}");
            }
            assert_eq!(ui.bubbles[0].text, raw);
        }
    }

    #[test]
    fn empty_stream_shows_step_only_in_bottom_pool() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let b = &mut ui.bubbles[1];
        b.phase = Phase::Streaming;
        b.text.clear();
        b.status = "正在读文件中".into();
        running_pool(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("正在读文件中"), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(!text.contains("..."), "{text}");
        assert_static_transcript(&ui);
    }

    #[test]
    fn live_status_is_absent_from_transcript_name_line() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let now = crate::protocol::now_ms();
        ui.bubbles[1].ts = now.saturating_sub(70_000);
        ui.bubbles[1].status = "正在读文件中".into();
        running_pool(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let speaker = format!("{} · copilot", ui.bubbles[1].from);
        let head = text.lines().find(|l| l.contains(&speaker)).unwrap_or("");
        assert!(!head.contains("正在读文件中"), "{head}\n{text}");
        assert!(text.contains("正在读文件中"), "{text}");
        assert!(!text.contains("分钟"), "{text}");
        assert!(!head.contains(&hhmm(now)), "{head}");
        assert_static_transcript(&ui);
    }

    #[test]
    fn next_step_only_status_is_not_shown_as_current_work() {
        let ui = sample();
        let text = super::working_line(&ui, "接下来：复验列表");
        assert!(text.contains("正在思考中"), "{text}");
        assert!(!text.contains("复验列表"), "{text}");
    }

    #[test]
    fn long_current_action_does_not_enter_transcript() {
        let mut ui = sample();
        let mut live = ui.bubbles[1].clone();
        live.status = format!("当前：{}\n接下来：不展开", "核对响应".repeat(30));
        ui.bubbles = vec![live];
        let (rows, _, _, _) = super::lines(&ui, 48);
        assert_eq!(rows.len(), 1);
        let text: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains(&format!("{} · copilot", ui.bubbles[0].from)),
            "{text}"
        );
        assert!(!text.contains("核对响应"), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(
            !text.contains("接下来：") && !text.contains("不展开"),
            "{text}"
        );
        assert_static_transcript(&ui);
    }

    #[test]
    fn spoken_turn_keeps_text_and_time_without_a_live_progress_row() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let ts = 1_700_000_000_000;
        let speaker = ui.bubbles[1].from.clone();
        ui.bubbles = vec![
            Bubble {
                job_id: Some("j".into()),
                scope: Scope::Room,
                peer: None,
                kind: Kind::Copilot,
                from: speaker.clone(),
                text: "先看输入框".into(),
                status: String::new(),
                phase: Phase::Done,
                ts,
            },
            Bubble {
                job_id: Some("j".into()),
                scope: Scope::Room,
                peer: None,
                kind: Kind::Copilot,
                from: speaker.clone(),
                text: String::new(),
                status: "正在读文件中".into(),
                phase: Phase::Thinking,
                ts: ts + 1_000,
            },
        ];
        running_pool(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let clock = hhmm(ts);
        let speaker = format!("{speaker} · copilot");
        let head = text.lines().find(|l| l.contains(&speaker)).unwrap_or("");
        assert!(!head.contains("正在读文件中"), "{head}");
        assert!(!head.contains(&clock), "{head}");
        let body = text
            .lines()
            .find(|l| l.contains("先看输入框"))
            .unwrap_or("");
        assert!(body.contains(&clock), "{body}\n{text}");
        let name_y = cell_y(&term, &speaker).unwrap();
        let text_y = text.lines().position(|l| l.contains("先看输入框")).unwrap() as u16;
        let spin_y = text
            .lines()
            .position(|l| l.contains("正在读文件中"))
            .unwrap() as u16;
        assert!(text_y > name_y, "{text}");
        assert!(spin_y > text_y, "{text}");
        assert_eq!(spin_y, ui.transcript_origin.1 + ui.transcript_size.1 + 1);
        assert!(!text.contains("分钟"), "{text}");
        assert!(!text.contains('╯'), "{text}");
        assert_static_transcript(&ui);
        assert_eq!(super::lines(&ui, 72).0.len(), 2);
    }

    #[test]
    fn transcript_is_unchanged_across_every_spinner_tick_and_live_phase() {
        let mut ui = sample();
        for phase in [Phase::Thinking, Phase::Streaming] {
            ui.bubbles[1].phase = phase;
            let baseline = super::lines(&ui, 72).0;
            for spin in 0..super::SPIN.len() {
                ui.spin = spin;
                ui.bubbles[1].status = format!("当前：核对步骤 {spin}");
                assert_eq!(super::lines(&ui, 72).0, baseline);
                assert_static_transcript(&ui);
            }
        }
    }

    #[test]
    fn system_line_is_rumi_dialogue() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.insert(
            0,
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Sys,
                from: RUMI.into(),
                text: "SYSMSG".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
        );
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let col = UnicodeWidthStr::width(PROMPT) as u16;
        let x = cell_x(&term, "SYSMSG").unwrap();
        assert!(cell_x(&term, RUMI).is_some());
        assert!(ui.name_marks.iter().any(|mark| mark.name == RUMI));
        assert_eq!(x, col, "body {x}");
        let body = cell_at(&term, "SYSMSG").unwrap();
        assert_eq!(fg_at(&term, body.0, body.1), Some(ui.palette.self_corner));
    }

    #[test]
    fn talk_with_rumi_is_normal_not_system_gray() {
        let backend = TestBackend::new(72, 20);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let ts = 1_700_000_000_000;
        ui.bubbles = vec![
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "alice".into(),
                text: "HEY".into(),
                status: String::new(),
                phase: Phase::Done,
                ts,
            },
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Sys,
                from: RUMI.into(),
                text: "alice，SAID".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: ts + 1_000,
            },
            presence("bob 进入", ts + 2_000),
            presence("连接断了: reset", ts + 3_000),
        ];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let mine = cell_at(&term, "HEY").unwrap();
        let reply = cell_at(&term, "SAID").unwrap();
        assert_eq!(fg_at(&term, mine.0, mine.1), Some(ui.palette.self_corner));
        assert_eq!(fg_at(&term, reply.0, reply.1), Some(ui.palette.self_corner));
        let entered = cell_at(&term, "bob").unwrap();
        let down = cell_at(&term, "reset").unwrap();
        assert_eq!(fg_at(&term, entered.0, entered.1), Some(ui.palette.dim));
        assert_eq!(fg_at(&term, down.0, down.1), Some(ui.palette.dim));
        let text = frame_text(&term);
        let record = text.lines().find(|l| l.contains("连接断了")).unwrap_or("");
        assert!(!record.contains("rumi"), "{record}");
        assert!(!record.contains('╯'), "{record}");
    }

    #[test]
    fn device_presence_lines_stay_records() {
        assert!(presence_tail("bob 进入"));
        assert!(presence_tail("ada 进入（桌面 · MacBook）"));
        assert!(presence_tail("ada 离开（手机 · Pixel）"));
        assert!(presence_tail("cara 离开: reset · ~/x"));
        assert!(system_action("ada 离开（未知）"));
        assert!(!presence_tail("hello 进入房间"));
    }

    #[test]
    fn presence_lines_are_gray_records() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let ts = 1_700_000_000_000;
        ui.bubbles = vec![
            presence("bob 进入", ts),
            presence("alice 离开", ts + 60_000),
            presence("cara 离开: reset · ~/x", ts + 120_000),
        ];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let enter = line_of(&text, "bob 进入");
        let leave = line_of(&text, "alice 离开");
        let why = line_of(&text, "cara 离开");
        assert_eq!(leave, enter + 1, "enter and leave each take a line\n{text}");
        assert_eq!(
            why,
            leave + 1,
            "leave with a reason stays one record\n{text}"
        );
        let entered = cell_at(&term, "bob").unwrap();
        let left = cell_at(&term, "alice").unwrap();
        assert_eq!(fg_at(&term, entered.0, entered.1), Some(ui.palette.dim));
        assert_eq!(fg_at(&term, left.0, left.1), Some(ui.palette.dim));
        assert_eq!(cell_y(&term, &hhmm(ts)), Some(entered.1));
        assert!(cell_x(&term, "rumi").is_none(), "{text}");
        assert!(cell_x(&term, "╯").is_none(), "{text}");
        assert!(cell_x(&term, "↩").is_none(), "{text}");
    }

    #[test]
    fn received_notices_are_gray_records_live_and_replayed() {
        let ts = 1_700_000_000_000;
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles = vec![presence("bob 进入", ts)];
            for (i, source) in ["Grok Bot", "max-aide", "用户"].iter().enumerate() {
                let text = dispatch_notice(source, "检查完成");
                let ts = ts + (i as u64 + 1) * 1_000;
                if replay {
                    apply_hist(&mut ui, Hist::Sys { text, ts });
                } else {
                    apply_server(&mut ui, ServerMsg::Sys { text, ts });
                }
            }
            let (lines, asks, replies, names) = super::lines(&ui, 72);
            assert_eq!(lines.len(), 4);
            assert!(asks.is_empty());
            assert!(replies.is_empty());
            assert!(names.is_empty());
            let backend = TestBackend::new(72, 16);
            let mut term = Terminal::new(backend).unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let text = frame_text(&term);
            for (i, source) in ["Grok Bot", "max-aide", "用户"].iter().enumerate() {
                let notice = format!("从 {source} 收到：检查完成");
                let y = line_of(&text, &notice) as u16;
                let x = first_glyph(&term, y).unwrap();
                assert_eq!(fg_at(&term, x, y), Some(ui.palette.dim));
                assert_eq!(line_of(&text, &notice), line_of(&text, "bob 进入") + i + 1);
                assert!(text
                    .lines()
                    .nth(y as usize)
                    .unwrap()
                    .contains(&hhmm(ts + (i as u64 + 1) * 1_000)));
            }
            assert!(cell_x(&term, "rumi").is_none(), "{text}");
            assert!(cell_x(&term, "╯").is_none(), "{text}");
            assert!(cell_x(&term, "↩").is_none(), "{text}");
        }
    }

    #[test]
    fn received_notice_matching_keeps_chat_as_dialogue() {
        let text = dispatch_notice("Grok Bot", "检查完成");
        assert!(system_action(&text));
        assert!(!system_action("从  收到：检查完成"));
        assert!(!system_action("我从 Grok Bot 收到：检查完成"));
        assert!(!system_action("从 Grok Bot 收到消息"));
        let mut bubble = presence(&text, 1_700_000_000_000);
        assert!(super::is_record(&bubble));
        for kind in [Kind::Human, Kind::Copilot] {
            bubble.kind = kind;
            assert!(!super::is_record(&bubble));
        }
    }

    #[test]
    fn completed_notice_is_a_single_system_record_in_conversation_view() {
        let ts = 1_700_000_000_000;
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            if replay {
                apply_hist(
                    &mut ui,
                    Hist::Prog {
                        job_id: "completed-job".into(),
                        scope: Scope::Room,
                        asker: "alice".into(),
                        runner: "coder".into(),
                        to: None,
                        phase: Phase::Accepted,
                        text: "修复登录 已完成".into(),
                        ts,
                    },
                );
            } else {
                apply_server(
                    &mut ui,
                    ServerMsg::Prog {
                        job_id: "completed-job".into(),
                        scope: Scope::Room,
                        asker: "alice".into(),
                        runner: "coder".into(),
                        to: None,
                        phase: Phase::Accepted,
                        text: "修复登录 已完成".into(),
                        ts,
                    },
                );
            }
            for width in [72, 16] {
                let (lines, asks, replies, names) = super::lines(&ui, width);
                assert!(asks.is_empty() && replies.is_empty() && names.is_empty());
                let mut text = String::new();
                for line in &lines {
                    assert!(line.width() <= width as usize);
                    for span in &line.spans {
                        if span.style == Style::default() {
                            continue;
                        }
                        text.push_str(&span.content);
                        let color = if span.content.contains('✓') {
                            ui.palette.online
                        } else {
                            ui.palette.dim
                        };
                        assert_eq!(span.style.fg, Some(color));
                    }
                }
                assert_eq!(text, format!("✓ 修复登录 已完成  {}", hhmm(ts)));
                if width == 72 {
                    assert_eq!(lines.len(), 1);
                } else {
                    assert!(lines.len() > 1);
                }
            }
            let mut term = Terminal::new(TestBackend::new(72, 16)).unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let text = frame_text(&term);
            assert_eq!(text.matches("✓ 修复登录 已完成").count(), 1, "{text}");
            for absent in ["coder", "╯", "↩"] {
                assert!(cell_x(&term, absent).is_none(), "{text}");
            }
            let y = line_of(&text, "修复登录 已完成") as u16;
            let x = first_glyph(&term, y).unwrap();
            assert_eq!(fg_at(&term, x, y), Some(ui.palette.online));
            assert_eq!(fg_at(&term, x + 2, y), Some(ui.palette.dim));
            let mut ordinary = ui.bubbles[0].clone();
            for kind in [Kind::Human, Kind::Copilot] {
                ordinary.kind = kind;
                assert!(!super::is_record(&ordinary));
            }
        }
    }

    #[test]
    fn other_system_records_keep_their_text_and_color_without_completion_mark() {
        let mut ui = sample();
        let ts = 1_700_000_000_000;
        for notice in ["bob 进入", "连接断了", "修复登录 已完成"] {
            let bubble = presence(notice, ts);
            let mut lines = Vec::new();
            super::push_record(&mut lines, &ui, &bubble, 72, false);
            let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(text, format!("  {notice}  {}", hhmm(ts)));
            assert_eq!(
                lines[0].spans.last().unwrap().style.fg,
                Some(ui.palette.dim)
            );
        }
        for phase in [Phase::Done, Phase::Error, Phase::Blocked] {
            let mut bubble = presence("修复登录 已完成", ts);
            bubble.phase = phase;
            ui.bubbles = vec![bubble];
            let (lines, _, _, _) = super::lines(&ui, 72);
            assert!(lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| !span.content.contains('✓')));
        }
    }

    #[test]
    fn blocked_notices_are_records_live_and_replayed() {
        let ts = 1_700_000_000_000;
        let notice = "请选择星砂方案";
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            let events = [
                Hist::Sys {
                    text: "星砂 进入".into(),
                    ts: ts + 1,
                },
                Hist::Prog {
                    job_id: "blocked-job".into(),
                    scope: Scope::Room,
                    asker: "云岬".into(),
                    runner: "星砂".into(),
                    to: None,
                    phase: Phase::Blocked,
                    text: notice.into(),
                    ts: ts + 2,
                },
            ];
            for event in events {
                if replay {
                    apply_hist(&mut ui, event);
                } else {
                    let msg = match event {
                        Hist::Sys { text, ts } => ServerMsg::Sys { text, ts },
                        Hist::Prog {
                            job_id,
                            scope,
                            asker,
                            runner,
                            to,
                            phase,
                            text,
                            ts,
                        } => ServerMsg::Prog {
                            job_id,
                            scope,
                            asker,
                            runner,
                            to,
                            phase,
                            text,
                            ts,
                        },
                        _ => unreachable!(),
                    };
                    apply_server(&mut ui, msg);
                }
            }
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![pending_task(notice, ts + 2)],
                    pool: None,
                },
            );
            assert_eq!(ui.bubbles.len(), 1);
            let (lines, asks, replies, names) = super::lines(&ui, 72);
            assert_eq!(lines.len(), 2);
            assert!(asks.is_empty() && replies.is_empty() && names.is_empty());
            let mut term = Terminal::new(TestBackend::new(72, 16)).unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let text = frame_text(&term);
            assert_eq!(text.matches(notice).count(), 1, "{text}");
            assert!(cell_x(&term, "╯").is_none(), "{text}");
            assert!(cell_x(&term, "↩").is_none(), "{text}");
            let y = line_of(&text, notice) as u16;
            let x = first_glyph(&term, y).unwrap();
            assert!(text
                .lines()
                .nth(y as usize)
                .unwrap()
                .trim_start()
                .starts_with("? "));
            assert_eq!(fg_at(&term, x, y), Some(ui.palette.gold));
            assert_eq!(fg_at(&term, x + 2, y), Some(ui.palette.dim));
            assert!(text
                .lines()
                .nth(y as usize)
                .unwrap()
                .contains(&hhmm(ts + 2)));
            // 重复任务快照只更新状态，不追加重复的待确认记录。
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![pending_task(notice, ts + 2)],
                    pool: None,
                },
            );
            let (lines, _, _, _) = super::lines(&ui, 72);
            assert_eq!(
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .filter(|span| span.content == "? ")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn blocked_notice_marker_preserves_wrapped_body_and_time() {
        let ts = 1_700_000_000_000;
        let notice = "请选择星砂的实时历史和窄屏展示方案";
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            if replay {
                apply_hist(
                    &mut ui,
                    Hist::Sys {
                        text: "星砂 进入".into(),
                        ts,
                    },
                );
            } else {
                apply_server(
                    &mut ui,
                    ServerMsg::Sys {
                        text: "星砂 进入".into(),
                        ts,
                    },
                );
            }
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![pending_task(notice, ts)],
                    pool: None,
                },
            );
            ui.bubbles.clear();
            for width in [12, 24, 72] {
                let (lines, asks, replies, names) = super::lines(&ui, width);
                assert!(asks.is_empty() && replies.is_empty() && names.is_empty());
                let rows: Vec<String> = lines
                    .iter()
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect()
                    })
                    .collect();
                assert!(rows[0].starts_with("? "));
                assert_eq!(
                    rows.iter()
                        .map(|row| row.matches('?').count())
                        .sum::<usize>(),
                    1
                );
                assert_eq!(lines[0].spans[0].style.fg, Some(ui.palette.gold));
                assert_eq!(
                    rows.iter().map(|row| &row[2..]).collect::<String>(),
                    format!("{notice}  {}", hhmm(ts))
                );
                for (index, line) in lines.iter().enumerate() {
                    assert!(line.width() <= width as usize);
                    if index > 0 {
                        assert!(rows[index].starts_with("  "));
                    }
                    for span in &line.spans[1..] {
                        assert_eq!(span.style.fg, Some(ui.palette.dim));
                    }
                }
            }
        }
    }

    #[test]
    fn blocked_notice_matching_keeps_chat_as_dialogue() {
        assert!(!system_action(" 待决"));
        assert!(!system_action("修复登录 待决后再实施"));
        let mut bubble = presence("修复登录 待决", 1_700_000_000_000);
        assert!(!super::is_record(&bubble));
        for kind in [Kind::Sys, Kind::Human, Kind::Copilot] {
            bubble.kind = kind;
            assert!(!super::is_record(&bubble));
            let mut ui = sample();
            ui.bubbles = vec![bubble.clone()];
            let (lines, _, _, _) = super::lines(&ui, 72);
            assert!(!lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content.contains('?')));
        }
        for text in [
            "bob 进入",
            "从 Grok Bot 收到：修复登录 待决后再实施",
            "修复登录 待决后再实施",
            "星砂 卡住了：等待外部恢复",
            "星砂 待确认",
            "星砂 待决",
        ] {
            let mut ui = sample();
            ui.bubbles = vec![presence(text, 1_700_000_000_000)];
            let (lines, _, _, _) = super::lines(&ui, 72);
            assert!(!lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content.contains('?')));
        }
    }

    fn pending_task(prompt: &str, ts: u64) -> crate::protocol::Task {
        let mut task = topic_task("stardust-task", &["blocked-job"]);
        task.from = "云岬".into();
        task.runner = "星砂".into();
        task.status = "blocked".into();
        task.updated_ms = ts;
        task.confirmation = Some(
            serde_json::from_value(serde_json::json!({
                "question": {
                    "id": "stardust-question", "version": "v1",
                    "prompt": prompt, "options": [], "allow_input": true
                },
                "answer": null
            }))
            .unwrap(),
        );
        task
    }

    #[test]
    fn blocked_notice_requires_current_unanswered_confirmation_in_visible_scope() {
        let mut ui = sample();
        ui.bubbles.clear();
        let task = pending_task("请选择星砂方案", 1_700_000_000_000);
        for variant in [
            "pending",
            "answered",
            "withdrawn",
            "running",
            "missing",
            "other-room",
        ] {
            let mut task = task.clone();
            match variant {
                "answered" => {
                    task.confirmation.as_mut().unwrap().answer = Some(
                        serde_json::from_value(serde_json::json!({
                            "task_id": task.id, "question_id": "stardust-question",
                            "version": "v1", "submission_id": "reply", "text": "已选择"
                        }))
                        .unwrap(),
                    )
                }
                "withdrawn" => task.confirmation.as_mut().unwrap().withdrawn = true,
                "running" => task.status = "running".into(),
                "missing" => task.confirmation = None,
                "other-room" => {
                    task.scope = Scope::Dm;
                    task.peer = Some("云岬".into());
                }
                _ => {}
            }
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![task],
                    pool: None,
                },
            );
            let (lines, _, _, _) = super::lines(&ui, 72);
            assert_eq!(
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .any(|span| span.content == "? " && span.style.fg == Some(ui.palette.gold)),
                variant == "pending",
                "{variant}"
            );
        }
    }

    #[test]
    fn blocked_notice_without_confirmation_never_marks_system_or_progress_text() {
        let ts = 1_700_000_000_000;
        for replay in [false, true] {
            for text in ["星砂 卡住了：等待恢复", "星砂 待确认", "星砂 待决"] {
                let mut ui = sample();
                ui.bubbles.clear();
                let mut task = pending_task(text, ts);
                task.confirmation = None;
                apply_server(
                    &mut ui,
                    ServerMsg::Tasks {
                        tasks: vec![task],
                        pool: None,
                    },
                );
                if replay {
                    apply_hist(
                        &mut ui,
                        Hist::Sys {
                            text: text.into(),
                            ts,
                        },
                    );
                    apply_hist(
                        &mut ui,
                        Hist::Prog {
                            job_id: "blocked-job".into(),
                            scope: Scope::Room,
                            asker: "云岬".into(),
                            runner: "星砂".into(),
                            to: None,
                            phase: Phase::Blocked,
                            text: text.into(),
                            ts,
                        },
                    );
                } else {
                    apply_server(
                        &mut ui,
                        ServerMsg::Sys {
                            text: text.into(),
                            ts,
                        },
                    );
                    apply_server(
                        &mut ui,
                        ServerMsg::Prog {
                            job_id: "blocked-job".into(),
                            scope: Scope::Room,
                            asker: "云岬".into(),
                            runner: "星砂".into(),
                            to: None,
                            phase: Phase::Blocked,
                            text: text.into(),
                            ts,
                        },
                    );
                }
                let (lines, _, _, _) = super::lines(&ui, 72);
                assert!(!lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .any(|span| span.content == "? " && span.style.fg == Some(ui.palette.gold)));
                assert!(lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .contains(text));
            }
        }
    }

    fn line_of(text: &str, needle: &str) -> usize {
        text.lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle} missing\n{text}"))
    }

    #[test]
    fn own_copilot_hides_name_others_keep_it() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.push(Bubble {
            job_id: Some("mine-bot".into()),
            scope: Scope::Room,
            peer: None,
            kind: Kind::Copilot,
            from: "alice".into(),
            text: "OWNBOT".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1_700_000_000_000,
        });
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(cell_x(&term, "alice").is_none());
        assert!(cell_x(&term, "bob · copilot").is_some());
        let bot = cell_at(&term, "copilot").unwrap();
        assert_eq!(fg_at(&term, bot.0, bot.1), Some(ui.palette.mention));
        assert!(cell_x(&term, "✶").is_none());
        assert!(cell_x(&term, "OWNBOT").is_some());
    }

    #[test]
    fn corners_follow_speaker_and_mentions_take_name_color() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "alice".into(),
                text: "MINE".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "问 @bob @alice @copilot".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
        ];
        assert_eq!(ui.palette.accent, Color::Rgb(186, 154, 255));
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let own = cell_at(&term, "╰").unwrap();
        let mine = cell_at(&term, "MINE").unwrap();
        assert_eq!(
            own.1,
            mine.1 + 1,
            "own corner should sit a line under the text"
        );
        assert_eq!(mine.0, own.0 + 2, "text should keep a line-height gap");
        assert_eq!(first_glyph(&term, own.1), Some(own.0));
        assert_eq!(fg_at(&term, own.0, own.1), Some(ui.palette.self_corner));
        assert_eq!(fg_at(&term, mine.0, mine.1), Some(ui.palette.self_corner));

        let name = cell_at(&term, "bob").unwrap();
        let ask = cell_at(&term, "问").unwrap();
        let corner = cell_at(&term, "╯").unwrap();
        assert!(cell_at(&term, "╭").is_none());
        assert!(
            cell_at(&term, "│").is_none(),
            "a single peer line has no link"
        );
        assert_eq!(ask.0, UnicodeWidthStr::width(PROMPT) as u16);
        assert_eq!(corner.1, ask.1 + 1, "tail corner sits under the text");
        assert_eq!(
            corner.0,
            ask.0 + 24,
            "corner sits two past the longest line"
        );
        assert!(corner.1 > name.1);
        assert_eq!(
            fg_at(&term, corner.0, corner.1),
            fg_at(&term, name.0, name.1)
        );
        assert_eq!(fg_at(&term, corner.0, corner.1), Some(ui.palette.mention));

        let at_bob = cell_at(&term, "@bob").unwrap();
        let at_me = cell_at(&term, "@alice").unwrap();
        let at_bot = cell_at(&term, "@copilot").unwrap();
        assert_eq!(fg_at(&term, at_bob.0, at_bob.1), Some(ui.palette.mention));
        assert_eq!(fg_at(&term, at_me.0, at_me.1), Some(ui.palette.mention));
        assert_eq!(fg_at(&term, at_bot.0, at_bot.1), Some(ui.palette.mention));
        assert_eq!(
            fg_at(&term, at_bob.0 + 1, at_bob.1),
            Some(ui.palette.mention),
            "@bob stays one blue token"
        );
        let plain = cell_at(&term, "问").unwrap();
        assert_eq!(fg_at(&term, plain.0, plain.1), Some(ui.palette.self_corner));
        assert_ne!(
            fg_at(&term, at_bob.0, at_bob.1),
            fg_at(&term, plain.0, plain.1)
        );
    }

    #[test]
    fn own_corner_stays_top_left_when_wrapped() {
        let backend = TestBackend::new(36, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Human,
            from: "alice".into(),
            text: format!("{}BBBBBBBB", "A".repeat(20)),
            status: String::new(),
            phase: Phase::Done,
            ts: 1_700_000_000_000,
        }];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let corner = cell_at(&term, "╰").unwrap();
        let top = cell_at(&term, &"A".repeat(20)).unwrap();
        let bot = cell_at(&term, "BBBBBBBB").unwrap();
        assert_eq!(
            corner.1,
            bot.1 + 1,
            "corner should sit a line under the text"
        );
        assert_eq!(top.0, corner.0 + 2, "text should keep a line-height gap");
        assert_eq!(
            bot.0,
            corner.0 + 2,
            "wrapped line should share the text column"
        );
    }

    #[test]
    fn peer_tail_corner_follows_the_longest_line() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Human,
            from: "bob".into(),
            text: "LONGLINE\nzz".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1_700_000_000_000,
        }];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let long = cell_at(&term, "LONGLINE").unwrap();
        let short = cell_at(&term, "zz").unwrap();
        let corner = cell_at(&term, "╯").unwrap();
        assert!(cell_at(&term, "│").is_none());
        assert!(cell_at(&term, "└").is_none());
        assert_eq!(long.0, UnicodeWidthStr::width(PROMPT) as u16);
        assert_eq!(short.0, long.0);
        assert_eq!(corner.1, short.1 + 1);
        assert_eq!(corner.0, long.0 + 9, "two past the longest line, not zz");
    }

    #[test]
    fn dialogue_wraps_at_reading_width_not_terminal() {
        let backend = TestBackend::new(120, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Human,
            from: "bob".into(),
            text: String::new(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1_700_000_000_000,
        }];
        let cols = term.backend().buffer().area.width as usize - 2;
        let edge = cols * 8 / 10;
        let peer_at = UnicodeWidthStr::width(PROMPT);
        let wrap = edge - peer_at - 2;
        ui.bubbles[0].text = "A".repeat(wrap + 20);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let top = cell_at(&term, &"A".repeat(wrap)).unwrap();
        assert!(cell_at(&term, &"A".repeat(wrap + 1)).is_none());
        assert_eq!(top.0, peer_at as u16, "peer text lines up with the input");
        let corner = cell_at(&term, "╯").unwrap();
        assert_eq!(
            corner.0 as usize,
            edge - 1,
            "tail corner stops at the 8/10 edge"
        );
    }

    #[test]
    fn nearby_turns_share_one_name() {
        let backend = TestBackend::new(72, 19);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let t = 1_700_000_000_000;
        ui.bubbles = vec![
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "ONE\nSTILL".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: t,
            },
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "TWO\nzz".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: t + 3 * 60 * 1000,
            },
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "LATER".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: t + 3 * 60 * 1000 + CLUSTER + 1,
            },
        ];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert_eq!(text.matches("bob").count(), 2, "{text}");
        assert_eq!(text.matches(&hhmm(t)).count(), 1, "{text}");
        assert_eq!(
            text.matches(&hhmm(t + 3 * 60 * 1000 + CLUSTER + 1)).count(),
            1,
            "{text}"
        );
        let one = cell_at(&term, "ONE").unwrap();
        let still = cell_at(&term, "STILL").unwrap();
        let two = cell_at(&term, "TWO").unwrap();
        let tail = cell_at(&term, "zz").unwrap();
        let later = cell_at(&term, "LATER").unwrap();
        let name = cell_at(&term, "bob").unwrap();
        assert_eq!(
            two.1,
            one.1 + 2,
            "link joins wrapped lines without a corner row"
        );
        assert_eq!(later.1, tail.1 + 4, "timestamped turn keeps a blank line");
        assert_eq!(text.matches('╯').count(), 2, "{text}");
        let corner = cell_at(&term, "╯").unwrap();
        assert_eq!(corner.1, tail.1 + 1, "only the tail line keeps a corner");
        assert_eq!(
            corner.0,
            two.0 + 4,
            "corner follows the last message, not zz"
        );
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, one.1)].symbol(), "│");
        assert_eq!(buf[(0, still.1)].symbol(), "│");
        assert_eq!(buf[(0, two.1)].symbol(), "└");
        assert_eq!(buf[(0, tail.1)].symbol(), " ");
        assert_eq!(buf[(0, later.1)].symbol(), " ");
        assert_eq!(still.0, one.0);
        assert_eq!(tail.0, two.0);
        assert_eq!(fg_at(&term, 0, one.1), fg_at(&term, name.0, name.1));
        assert_eq!(fg_at(&term, 0, two.1), Some(ui.palette.mention));
    }

    fn topic_task(id: &str, jobs: &[&str]) -> crate::protocol::Task {
        serde_json::from_value(serde_json::json!({
            "id": id, "job_id": jobs.last().unwrap(), "jobs": jobs,
            "scope": "room", "peer": null, "from": "alice", "runner": RUMI,
            "title": id, "status": "done", "result": "", "updated_ms": 1
        }))
        .unwrap()
    }

    #[test]
    fn stopped_notice_shows_title_and_root_id_without_changing_terminal_text() {
        for replay in [false, true] {
            for job in ["root", "first", "next"] {
                let mut ui = sample();
                ui.bubbles.clear();
                let stopped = Hist::Prog {
                    job_id: job.into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: RUMI.into(),
                    to: None,
                    phase: Phase::Error,
                    text: STOPPED.into(),
                    ts: 1,
                };
                if replay {
                    apply_hist(&mut ui, stopped);
                } else {
                    apply_server(
                        &mut ui,
                        ServerMsg::Prog {
                            job_id: job.into(),
                            scope: Scope::Room,
                            asker: "alice".into(),
                            runner: RUMI.into(),
                            to: None,
                            phase: Phase::Error,
                            text: STOPPED.into(),
                            ts: 1,
                        },
                    );
                }
                let mut task = topic_task("root", &["first", "next"]);
                task.title = "修复虚构灯塔".into();
                apply_server(
                    &mut ui,
                    ServerMsg::Tasks {
                        tasks: vec![task],
                        pool: None,
                    },
                );
                let (rows, asks, replies, _) = super::lines(&ui, 120);
                let rendered: String = rows
                    .iter()
                    .flat_map(|row| row.spans.iter())
                    .map(|span| span.content.as_ref())
                    .collect();
                assert!(
                    rendered.contains("已停止 · 修复虚构灯塔 [root]"),
                    "{rendered}"
                );
                assert!(asks.is_empty());
                assert!(replies.is_empty());
                assert_eq!(ui.bubbles[0].text, STOPPED);
                assert_eq!(ui.bubbles[0].phase, Phase::Error);
            }
        }
    }

    #[test]
    fn stopped_notice_without_matching_snapshot_keeps_job_id() {
        for mismatched_scope in [false, true] {
            let mut ui = sample();
            ui.bubbles = vec![Bubble {
                job_id: Some("next".into()),
                scope: Scope::Room,
                peer: None,
                kind: Kind::Copilot,
                from: RUMI.into(),
                text: STOPPED.into(),
                status: String::new(),
                phase: Phase::Error,
                ts: 1,
            }];
            if mismatched_scope {
                let mut task = topic_task("private-root", &["next"]);
                task.scope = Scope::Dm;
                task.peer = Some("private-peer".into());
                task.title = "private-title".into();
                apply_server(
                    &mut ui,
                    ServerMsg::Tasks {
                        tasks: vec![task],
                        pool: None,
                    },
                );
            }
            let (rows, asks, replies, _) = super::lines(&ui, 120);
            let rendered: String = rows
                .iter()
                .flat_map(|row| row.spans.iter())
                .map(|span| span.content.as_ref())
                .collect();
            assert!(rendered.contains("已停止 [next]"), "{rendered}");
            assert!(!rendered.contains("private"));
            assert!(asks.is_empty());
            assert!(replies.is_empty());
        }
    }

    fn topic_reply(ui: &mut super::UiState, replay: bool, job: &str, text: &str, ts: u64) {
        if replay {
            apply_hist(
                ui,
                Hist::Prog {
                    job_id: job.into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: RUMI.into(),
                    to: None,
                    phase: Phase::Done,
                    text: text.into(),
                    ts,
                },
            );
        } else {
            apply_server(
                ui,
                ServerMsg::Prog {
                    job_id: job.into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: RUMI.into(),
                    to: None,
                    phase: Phase::Done,
                    text: text.into(),
                    ts,
                },
            );
        }
    }

    #[test]
    fn task_topic_connects_continuations_after_snapshot_without_a_time_limit() {
        let ts = 1_700_000_000_000;
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            topic_reply(&mut ui, replay, "root", "FIRST\n\n完整正文", ts);
            topic_reply(&mut ui, replay, "next", "SECOND\n末行", ts + CLUSTER + 1);
            ui.bubbles.last_mut().unwrap().from = "rumi".into();
            let (_, _, replies, names) = super::lines(&ui, 72);
            assert_eq!(names.len(), 2);
            assert_eq!(replies.len(), 2);
            let snapshot = ServerMsg::Tasks {
                tasks: vec![topic_task("root", &["first", "next"])],
                pool: None,
            };
            let encoded = serde_json::to_string(&snapshot).unwrap();
            apply_server(&mut ui, serde_json::from_str(&encoded).unwrap());
            let original: Vec<_> = ui.bubbles.iter().map(|b| b.text.clone()).collect();
            for width in [16, 72] {
                let (lines, asks, replies, names) = super::lines(&ui, width);
                assert!(asks.is_empty());
                assert_eq!(names.len(), 1);
                assert_eq!(replies.len(), 1);
                assert!(replies[0].text.contains("FIRST 完整正文"));
                assert!(replies[0].text.contains("SECOND 末行"));
                let rows: Vec<String> = lines
                    .iter()
                    .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                    .collect();
                let first = line_of(&rows.join("\n"), "FIRST");
                let second = line_of(&rows.join("\n"), "SECOND");
                assert!(rows[first].starts_with('│'));
                assert!(rows[second].starts_with('└'));
                let bodies: Vec<_> = rows[first..second + 2]
                    .iter()
                    .map(|row| row.chars().skip(2).collect::<String>())
                    .collect();
                assert_eq!(bodies.join("\n"), "FIRST\n\n完整正文\nSECOND\n末行");
                assert_eq!(rows.join("\n").matches('╯').count(), 1);
                assert!(lines.iter().all(|line| line.width() <= width as usize));
            }
            assert_eq!(
                ui.bubbles
                    .iter()
                    .map(|b| b.text.clone())
                    .collect::<Vec<_>>(),
                original
            );
        }
    }

    #[test]
    fn task_topic_links_interleaved_replies_without_reordering_or_merging_quotes() {
        for replay in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            ui.tasks.sync(vec![
                topic_task("a", &["a1", "a2"]),
                topic_task("b", &["b1", "b2"]),
            ]);
            for (index, (job, text)) in [
                ("a1", "ALPHA1"),
                ("b1", "BETA1"),
                ("a2", "ALPHA2"),
                ("b2", "BETA2"),
            ]
            .into_iter()
            .enumerate()
            {
                topic_reply(&mut ui, replay, job, text, 1_700_000_000_000 + index as u64);
                if index == 0 {
                    ui.bubbles.push(presence("bob 进入", 1_700_000_000_000));
                    let mut human = presence("USER", 1_700_000_000_000);
                    human.kind = Kind::Human;
                    human.from = "bob".into();
                    ui.bubbles.push(human);
                }
            }
            for width in [16, 72] {
                let (lines, _, replies, _) = super::lines(&ui, width);
                let rows: Vec<String> = lines
                    .iter()
                    .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                    .collect();
                let text = rows.join("\n");
                let sequence = ["ALPHA1", "bob 进入", "USER", "BETA1", "ALPHA2", "BETA2"];
                let positions: Vec<_> = sequence.iter().map(|s| line_of(&text, s)).collect();
                assert!(positions.windows(2).all(|p| p[0] < p[1]), "{text}");
                for (body, glyph) in [
                    ("ALPHA1", '│'),
                    ("BETA1", '│'),
                    ("ALPHA2", '└'),
                    ("BETA2", '└'),
                ] {
                    assert!(rows[line_of(&text, body)].starts_with(glyph), "{text}");
                    assert_eq!(text.matches(body).count(), 1);
                    let quote = replies.iter().find(|r| r.text.contains(body)).unwrap();
                    for other in ["ALPHA1", "BETA1", "ALPHA2", "BETA2"] {
                        assert_eq!(quote.text.contains(other), other == body);
                    }
                }
                assert!(!rows[line_of(&text, "USER")].starts_with('│'));
                assert!(lines.iter().all(|line| line.width() <= width as usize));
            }
        }
    }

    #[test]
    fn task_topic_does_not_guess_from_body_job_or_another_scope() {
        let ts = 1_700_000_000_000;
        let mut ui = sample();
        let mut task = topic_task("a", &["job"]);
        for scope in [None, Some(Scope::Dm), Some(Scope::Room)] {
            ui.bubbles.clear();
            let mut tasks = Vec::new();
            if let Some(scope) = scope {
                task.scope = scope;
                task.peer = Some("bob".into());
                tasks.push(task.clone());
            }
            ui.tasks.sync(tasks);
            for index in 0..2 {
                let mut bubble = presence("SAME BODY", ts + index);
                bubble.job_id = Some("job".into());
                ui.bubbles.push(bubble);
            }
            let (lines, _, replies, names) = super::lines(&ui, 72);
            assert_eq!(names.len(), 2);
            assert_eq!(replies.len(), 2);
            assert!(lines
                .iter()
                .flat_map(|l| &l.spans)
                .all(|s| !s.content.contains('│') && !s.content.contains('└')));
        }
        ui.tasks
            .sync(vec![topic_task("a", &["job1"]), topic_task("b", &["job2"])]);
        for (index, b) in ui.bubbles.iter_mut().enumerate() {
            b.job_id = Some(format!("job{}", index + 1));
        }
        let (_, _, replies, names) = super::lines(&ui, 72);
        assert_eq!(names.len(), 2);
        assert_eq!(replies.len(), 2);
    }

    #[test]
    fn task_topic_keeps_room_and_private_threads_isolated() {
        let mut ui = sample();
        ui.bubbles.clear();
        let mut tasks = Vec::new();
        for (id, peer) in [
            ("ROOM", None),
            ("BOB", Some("bob")),
            ("CAROL", Some("carol")),
        ] {
            let mut task = topic_task(id, &["j1", "j2"]);
            if let Some(peer) = peer {
                task.scope = Scope::Dm;
                task.peer = Some(peer.into());
            }
            for (index, job) in ["j1", "j2"].into_iter().enumerate() {
                let mut bubble = presence(&format!("{id}{index}"), index as u64);
                bubble.scope = task.scope;
                bubble.peer = task.peer.clone();
                bubble.job_id = Some(job.into());
                ui.bubbles.push(bubble);
            }
            tasks.push(task);
        }
        ui.tasks.sync(tasks);
        for (id, view) in [
            ("ROOM", super::View::Room),
            ("BOB", super::View::Dm("bob".into())),
            ("CAROL", super::View::Dm("carol".into())),
        ] {
            ui.view = view;
            for width in [16, 72] {
                let (lines, _, replies, names) = super::lines(&ui, width);
                assert_eq!(names.len(), 1);
                assert_eq!(replies.len(), 1);
                let text: String = lines
                    .iter()
                    .flat_map(|l| &l.spans)
                    .map(|s| s.content.as_ref())
                    .collect();
                assert!(text.contains('│') && text.contains('└'));
                for other in ["ROOM", "BOB", "CAROL"] {
                    assert_eq!(text.contains(other), id == other);
                    assert_eq!(replies[0].text.contains(other), id == other);
                }
            }
        }
    }

    #[test]
    fn technical_error_gets_an_ask_button() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Copilot,
            from: "bob".into(),
            text: "tried the build\nerror: boom\n   at src/client/tui.rs:1".into(),
            status: String::new(),
            phase: Phase::Error,
            ts: 1_700_000_000_000,
        }];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let corner = cell_at(&term, "╯").unwrap();
        let reply = cell_at(&term, "↩").unwrap();
        let btn = cell_at(&term, "⚠").unwrap();
        assert_eq!(reply.1, corner.1, "reply sits on the tail corner row");
        assert_eq!(reply.0, corner.0 + 2);
        assert_eq!(fg_at(&term, reply.0, reply.1), Some(ui.palette.reply));
        assert_eq!(btn.1, corner.1);
        assert_eq!(btn.0, reply.0 + 2, "error icon sits beside reply");
        assert!(cell_at(&term, "问").is_none(), "{}", frame_text(&term));
        assert_eq!(ui.ask_marks.len(), 1);
        assert_eq!(ui.ask_marks[0].x, btn.0 - 1);
        assert_eq!(ui.ask_marks[0].y, btn.1);
        assert_eq!(ui.reply_marks.len(), 1);
        assert_eq!(ui.reply_marks[0].x, reply.0 - 1);
        assert_eq!(ui.reply_marks[0].y, reply.1);
        let sent = &ui.ask_marks[0].text;
        assert!(sent.contains("error: boom"), "{sent}");
        assert!(sent.contains("at src"), "{sent}");
        assert!(!sent.contains("tried"), "{sent}");
        assert!(sent.contains("bob"));
        let quoted = &ui.reply_marks[0].text;
        assert!(quoted.starts_with("↩ "), "{quoted}");
        assert!(quoted.contains("bob"), "{quoted}");
        assert!(quoted.contains("tried"), "{quoted}");
        assert!(quoted.contains("src/client/tui.rs"), "{quoted}");
        assert!(!quoted.contains('…'), "{quoted}");
    }

    #[test]
    fn plain_and_stopped_have_no_ask_button() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles = vec![
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "this is an error in chat".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Copilot,
                from: "bob".into(),
                text: "已停止".into(),
                status: String::new(),
                phase: Phase::Error,
                ts: 1_700_000_060_000,
            },
        ];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(cell_at(&term, "问").is_none(), "{}", frame_text(&term));
        assert!(cell_at(&term, "⚠").is_none(), "{}", frame_text(&term));
        assert!(ui.ask_marks.is_empty());
        assert_eq!(ui.reply_marks.len(), 1, "{}", frame_text(&term));
        assert!(ui.reply_marks[0].text.contains("this is an error in chat"));
        assert!(!ui.reply_marks[0].text.contains("已停止"));
    }

    #[test]
    fn unsettled_reply_keeps_status_only_in_pool_until_final() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        let speaker = ui.bubbles[1].from.clone();
        ui.bubbles = vec![Bubble {
            job_id: Some("j".into()),
            scope: Scope::Room,
            peer: None,
            kind: Kind::Copilot,
            from: speaker.clone(),
            text: "HALF".into(),
            status: "正在读文件中".into(),
            phase: Phase::Streaming,
            ts: 1_700_000_000_000,
        }];
        running_pool(&mut ui);
        let speaker = format!("{speaker} · copilot");
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let ts = hhmm(1_700_000_000_000);
        let head = text.lines().find(|l| l.contains(&speaker)).unwrap_or("");
        assert!(!head.contains("正在读文件中"), "{head}");
        assert_static_transcript(&ui);
        assert!(!head.contains(&ts), "{head}");
        assert!(!text.contains(&ts), "{text}");
        assert_eq!(text.matches("正在读文件中").count(), 1, "{text}");
        assert!(!text.contains("HALF"), "{text}");
        assert!(!text.contains('▍'), "{text}");
        assert!(!text.contains('╯'), "{text}");
        assert!(!text.contains('╰'), "{text}");

        ui.bubbles[0].phase = Phase::Replace;
        ui.bubbles[0].text = "DRAFT".into();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("正在读文件中"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");

        ui.bubbles[0].phase = Phase::Done;
        ui.bubbles[0].text = "FINAL".into();
        ui.task_pool.as_mut().unwrap().slots = vec![None, None, None];
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let body = cell_at(&term, "FINAL").unwrap();
        let corner = cell_at(&term, "╯").unwrap();
        assert_eq!(corner.1, body.1 + 1, "corner waits until the reply settles");
        let text = frame_text(&term);
        let head = text.lines().find(|l| l.contains(&speaker)).unwrap_or("");
        assert!(head.contains(&ts), "{head}");
        assert!(!head.contains("正在读文件中"), "{head}");
        assert!(!text.contains("HALF"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");
        assert!(!text.contains('▍'), "{text}");
        assert!(super::SPIN.iter().all(|spin| !text.contains(spin)));
    }

    #[test]
    fn speaker_name_is_a_click_target() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let bob = cell_at(&term, "bob").unwrap();
        let hit = ui
            .name_marks
            .iter()
            .find(|m| m.name == "bob" && m.y == bob.1)
            .expect("bob");
        assert_eq!(hit.x, bob.0);
        assert_eq!(hit.w, 3);
        let copilot = cell_at(&term, "copilot").unwrap();
        let bot = ui
            .name_marks
            .iter()
            .find(|m| m.name == "copilot")
            .expect("copilot");
        assert_eq!((bot.x, bot.y, bot.w), (copilot.0, copilot.1, 7));
        let ts = hhmm(1_700_000_000_000);
        let time = cell_at(&term, &ts).unwrap();
        assert!(ui.name_marks.iter().all(|m| m.x != time.0 || m.y != time.1));
    }

    #[test]
    fn rumi_name_is_visible_and_clickable_for_dialogue_and_legacy_alias() {
        for from in [RUMI, "rumi"] {
            for kind in [Kind::Sys, Kind::Copilot] {
                for width in [24, 72] {
                    let mut ui = sample();
                    let mut bubble = presence("回答正文", 1_700_000_000_000);
                    bubble.from = from.into();
                    bubble.kind = kind;
                    ui.bubbles = vec![bubble];
                    let mut term = Terminal::new(TestBackend::new(width, 18)).unwrap();
                    term.draw(|f| draw(f, &mut ui)).unwrap();
                    let name = cell_at(&term, RUMI).expect("rumi-bot name");
                    assert_eq!(fg_at(&term, name.0, name.1), Some(ui.palette.mention));
                    let hit = ui.name_marks.iter().find(|m| m.name == RUMI).unwrap();
                    assert_eq!((hit.x, hit.y, hit.w), (name.0, name.1, 8));
                    assert!(frame_text(&term).contains("回答正文"));
                    let body = cell_at(&term, "回").unwrap();
                    assert_eq!(body.0, UnicodeWidthStr::width(PROMPT) as u16);
                    assert_eq!(fg_at(&term, body.0, body.1), Some(ui.palette.self_corner));
                    assert!(body.1 > name.1);
                    assert!(cell_x(&term, "copilot").is_none());
                    super::super::input::click_name(&mut ui, name.0 + 7, name.1);
                    assert_eq!(ui.input, "@rumi-bot ");
                    assert_eq!(ui.cursor, ui.input.chars().count());
                }
            }
        }
    }

    #[test]
    fn copilot_label_splits_into_two_names() {
        let chips = name_chips("李雷 · copilot", "李雷 · copilot");
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].name, "李雷");
        assert_eq!((chips[0].at, chips[0].w), (0, 4));
        assert_eq!(chips[1].name, "copilot");
        assert_eq!((chips[1].at, chips[1].w), (7, 7));
        let cut = name_chips("李雷 · copilot", "李…");
        assert_eq!(cut.len(), 1);
        assert_eq!(cut[0].name, "李雷");
        assert_eq!(cut[0].w, UnicodeWidthStr::width("李…"));
    }

    #[test]
    fn mention_stays_literal_and_blue() {
        let ui = sample();
        let raw = "问 @bob 和 @张三。";
        let spans = paint_mentions(&ui, raw, Style::default());
        let painted: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(painted, raw);
        let bob = spans.iter().find(|s| s.content.as_ref() == "@bob").unwrap();
        let name = spans
            .iter()
            .find(|s| s.content.as_ref() == "@张三")
            .unwrap();
        assert_eq!(bob.style.fg, Some(ui.palette.mention));
        assert_eq!(name.style.fg, Some(ui.palette.mention));
        assert_eq!(ui.palette.mention, Color::Rgb(90, 170, 255));
    }

    #[test]
    fn email_is_not_a_mention() {
        let ui = sample();
        let spans = paint_mentions(&ui, "user@bob.com", Style::default());
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content.as_ref(), "user@bob.com");
        assert!(spans[0].style.fg.is_none());
    }
}
