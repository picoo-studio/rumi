//! 对话气泡：名字、时间、思考态、空态、正文里的 @。

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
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
        && (a.kind != Kind::Llm || a.job_id == b.job_id)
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
    } else if head.kind == Kind::Llm && own {
        "llm".into()
    } else if head.kind == Kind::Llm {
        format!("{}{AGENT_SEP}llm", head.from)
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
                let title = crate::agent::llm::one_line(&task.title);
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
    if b.kind == Kind::Llm {
        return if b.from.is_empty() {
            "llm".into()
        } else {
            format!("{}{AGENT_SEP}llm", b.from)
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
    for mut line in paint_markdown(ui, text, base) {
        if line.is_empty() {
            line.push(Span::styled(String::new(), base));
        }
        if line_plain(&line).starts_with("↩ ") {
            for span in &mut line {
                span.style = Style::default().fg(ui.palette.dim);
            }
        }
        rows.extend(wrap_spans(line, width));
    }
    if rows.is_empty() {
        rows.push(vec![Span::styled(String::new(), base)]);
    }
    rows
}

fn paint_markdown(ui: &UiState, text: &str, base: Style) -> Vec<Vec<Span<'static>>> {
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut styles = vec![base];
    let mut list_stack: Vec<ListState> = Vec::new();
    let mut quote_depth = 0usize;
    let mut in_item = false;
    let mut in_code_block = false;
    let mut at_line_start = true;
    let mut heading_level = 0usize;
    let mut heading_mode = false;
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);

    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Strong => styles.push(current_style(&styles).add_modifier(Modifier::BOLD)),
                Tag::Emphasis => styles.push(current_style(&styles).add_modifier(Modifier::ITALIC)),
                Tag::Strikethrough => {
                    styles.push(current_style(&styles).add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::Link { .. } => styles.push(
                    current_style(&styles)
                        .fg(ui.palette.mention)
                        .add_modifier(Modifier::UNDERLINED),
                ),
                Tag::Heading { level, .. } => {
                    ensure_line_start(&mut lines, &mut at_line_start);
                    heading_level = heading_level.saturating_add(1);
                    heading_mode = true;
                    let mut style = current_style(&styles)
                        .fg(ui.palette.summary)
                        .add_modifier(Modifier::BOLD);
                    if level as u8 <= 2 {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    styles.push(style);
                }
                Tag::BlockQuote(_) => {
                    ensure_line_start(&mut lines, &mut at_line_start);
                    quote_depth = quote_depth.saturating_add(1);
                }
                Tag::List(start) => {
                    list_stack.push(ListState {
                        ordered: start,
                        next: start.unwrap_or(1),
                    });
                    ensure_line_start(&mut lines, &mut at_line_start);
                }
                Tag::Item => {
                    ensure_line_start(&mut lines, &mut at_line_start);
                    append_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        list_stack.last_mut(),
                        heading_mode,
                    );
                    in_item = true;
                    at_line_start = false;
                }
                Tag::CodeBlock(_) => {
                    ensure_line_start(&mut lines, &mut at_line_start);
                    in_code_block = true;
                    styles.push(current_style(&styles).fg(ui.palette.summary));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Strong
                | TagEnd::Emphasis
                | TagEnd::Strikethrough
                | TagEnd::Link
                | TagEnd::CodeBlock => {
                    if styles.len() > 1 {
                        styles.pop();
                    }
                    if matches!(tag, TagEnd::CodeBlock) {
                        in_code_block = false;
                        ensure_newline(&mut lines, &mut at_line_start);
                    }
                }
                TagEnd::Heading(_) => {
                    if styles.len() > 1 {
                        styles.pop();
                    }
                    heading_level = heading_level.saturating_sub(1);
                    heading_mode = heading_level > 0;
                    ensure_newline(&mut lines, &mut at_line_start);
                }
                TagEnd::Paragraph => ensure_newline(&mut lines, &mut at_line_start),
                TagEnd::BlockQuote(_) => {
                    quote_depth = quote_depth.saturating_sub(1);
                    ensure_newline(&mut lines, &mut at_line_start);
                }
                TagEnd::Item => {
                    in_item = false;
                    ensure_newline(&mut lines, &mut at_line_start);
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    ensure_newline(&mut lines, &mut at_line_start);
                }
                _ => {}
            },
            Event::Text(text) => {
                if at_line_start {
                    append_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        in_item.then_some(list_stack.last_mut()).flatten(),
                        heading_mode,
                    );
                    at_line_start = false;
                }
                let style = current_style(&styles);
                append_mentions(ui, &mut lines, text.as_ref(), style);
            }
            Event::Code(code) => {
                if at_line_start {
                    append_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        in_item.then_some(list_stack.last_mut()).flatten(),
                        heading_mode,
                    );
                    at_line_start = false;
                }
                let style = current_style(&styles).fg(ui.palette.summary);
                append_mentions(ui, &mut lines, code.as_ref(), style);
            }
            Event::SoftBreak => {
                if in_code_block {
                    ensure_newline(&mut lines, &mut at_line_start);
                } else {
                    if at_line_start {
                        append_prefix(
                            ui,
                            &mut lines,
                            quote_depth,
                            in_item.then_some(list_stack.last_mut()).flatten(),
                            heading_mode,
                        );
                    }
                    append_mentions(ui, &mut lines, " ", current_style(&styles));
                    at_line_start = false;
                }
            }
            Event::HardBreak => ensure_newline(&mut lines, &mut at_line_start),
            Event::Rule => {
                ensure_line_start(&mut lines, &mut at_line_start);
                let style = Style::default().fg(ui.palette.dim);
                if let Some(line) = lines.last_mut() {
                    line.push(Span::styled("─".repeat(12), style));
                }
                ensure_newline(&mut lines, &mut at_line_start);
            }
            Event::Html(raw) => {
                if at_line_start {
                    append_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        in_item.then_some(list_stack.last_mut()).flatten(),
                        heading_mode,
                    );
                    at_line_start = false;
                }
                append_mentions(ui, &mut lines, raw.as_ref(), current_style(&styles));
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                if at_line_start {
                    append_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        in_item.then_some(list_stack.last_mut()).flatten(),
                        heading_mode,
                    );
                    at_line_start = false;
                }
                let style = current_style(&styles).fg(ui.palette.summary);
                append_mentions(ui, &mut lines, math.as_ref(), style);
            }
            _ => {}
        }
    }

    while lines.last().is_some_and(|line| line.is_empty()) && lines.len() > 1 {
        lines.pop();
    }
    lines
}

fn line_plain(spans: &[Span<'static>]) -> String {
    let mut text = String::new();
    for span in spans {
        text.push_str(span.content.as_ref());
    }
    text
}

fn current_style(styles: &[Style]) -> Style {
    *styles.last().unwrap_or(&Style::default())
}

fn ensure_line_start(lines: &mut Vec<Vec<Span<'static>>>, at_line_start: &mut bool) {
    if !*at_line_start || lines.last().is_none_or(|line| !line.is_empty()) {
        lines.push(Vec::new());
    }
    *at_line_start = true;
}

fn ensure_newline(lines: &mut Vec<Vec<Span<'static>>>, at_line_start: &mut bool) {
    if lines.last().is_none_or(|line| !line.is_empty()) {
        lines.push(Vec::new());
    }
    *at_line_start = true;
}

fn append_prefix(
    ui: &UiState,
    lines: &mut Vec<Vec<Span<'static>>>,
    quote_depth: usize,
    list: Option<&mut ListState>,
    heading_mode: bool,
) {
    let Some(line) = lines.last_mut() else {
        return;
    };
    if !line.is_empty() {
        return;
    }
    if quote_depth > 0 {
        let quote_style = Style::default().fg(ui.palette.dim);
        line.push(Span::styled("│ ".repeat(quote_depth), quote_style));
    }
    if heading_mode {
        line.push(Span::styled(
            "▎ ".to_string(),
            Style::default().fg(ui.palette.dim),
        ));
    }
    if let Some(list) = list {
        let marker = if let Some(next) = list.ordered {
            list.next += 1;
            format!("{}. ", next)
        } else {
            "• ".to_string()
        };
        line.push(Span::styled(
            marker,
            Style::default().fg(ui.palette.summary),
        ));
    }
}

fn append_mentions(ui: &UiState, lines: &mut Vec<Vec<Span<'static>>>, text: &str, base: Style) {
    let spans = paint_mentions(ui, text, base);
    if let Some(line) = lines.last_mut() {
        line.extend(spans);
    }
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
                spans.push(Span::styled(text[i..end].to_string(), base.fg(color)));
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

#[derive(Clone, Copy)]
struct ListState {
    ordered: Option<u64>,
    next: u64,
}

fn mention_at(ui: &UiState, text: &str, at: usize) -> Option<(usize, Color)> {
    let after = &text[at + 1..];
    if after.is_empty() {
        return None;
    }
    let mut names = Vec::with_capacity(ui.peers.len() + 3);
    names.push("llm".to_string());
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
    use super::*;

    #[test]
    fn markdown_formats_basic_blocks_and_inline() {
        let ui = crate::client::tui::tests::sample();
        let lines = paint_body(
            &ui,
            "# 标题\n- **重点** 与 `代码`\n> 引用",
            Style::default().fg(ui.palette.self_corner),
            120,
        );
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(rendered.iter().any(|line| line.contains("▎ 标题")));
        assert!(rendered.iter().any(|line| line.contains("• 重点 与 代码")));
        assert!(rendered.iter().any(|line| line.contains("│ 引用")));
    }

    #[test]
    fn markdown_preserves_mention_highlight_inside_bold() {
        let ui = crate::client::tui::tests::sample();
        let lines = paint_body(
            &ui,
            "**@bob**",
            Style::default().fg(ui.palette.self_corner),
            120,
        );
        let mention = lines
            .iter()
            .flat_map(|line| line.iter())
            .find(|span| span.content.as_ref() == "@bob")
            .expect("mention span");
        assert_eq!(mention.style.fg, Some(ui.palette.mention));
        assert!(mention.style.add_modifier.contains(Modifier::BOLD));
    }
}
