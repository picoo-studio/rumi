//! Main TUI rendering: transcript (viewport-sliced cache), composer, and footer.

use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

use super::app::{Entry, Group, LinkHit, TOKEN_ANIM_MS, TokenAnim, UiState};
use super::detail;
use super::links::{LinkSpan, RenderLine};
use super::markdown::{self, wrap_lines};
use super::paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const INPUT_MAX_ROWS: usize = 6;
const BODY_INDENT: &str = "  ";
/// 上下文超过此值后底栏数字改用告警色并提示 `/compact`。
pub(super) const CONTEXT_WARN_TOKENS: u64 = 150_000;
/// 单段回复（一段带发言名）下方的空行数：用户 01-01 先要 +1、再要 +2，定 4 行；
/// 折叠成一回合的多段回复不照这个数，段间与结束仍只空 1 行。
const REPLY_TAIL_BLANKS: usize = 4;

enum BlockRef { Cached(usize), Owned(Vec<RenderLine>) }

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    let area = frame.area(); ui.screen_width = area.width; ui.panel_hits.clear();
    let (composer, caret) = composer_lines(ui, area.width.saturating_sub(2) as usize);
    let has_approval = ui.pending_approval.is_some();
    let cand_lines = if has_approval || ui.candidates.is_empty() {
        0u16
    } else {
        (super::candidates::CAND_MAX.min(ui.candidates.len()) + 1) as u16
    };
    let composer_h = composer.len().clamp(1, INPUT_MAX_ROWS) as u16;
    let input_h = if has_approval {
        APPROVAL_BOX_H
    } else {
        composer_h + cand_lines
    };
    // 权限弹窗与 / # @ 候选列表统一：顶线上方空 CHOICE_TOP_GAP（2）行，内容全部融入两线框内。
    let box_h = if has_approval || cand_lines > 0 {
        super::candidates::CHOICE_TOP_GAP as u16
    } else {
        0
    };

    let chunks = Layout::vertical([Constraint::Min(3), Constraint::Length(box_h), Constraint::Length(1), Constraint::Length(input_h), Constraint::Length(1), Constraint::Length(1)]).split(area);

    let (left_w, gap_area, detail_area) = if ui.panel.is_open() && chunks[0].width >= detail::MIN_TOTAL_WIDTH {
        // `panel_percent` 热加载（`~/.rumi/config.json`；1s 轮询里更新到 `ui.panel_percent`）
        let pw = detail::panel_width(chunks[0].width, ui.panel_percent);
        let gap = detail::PANEL_GAP.min(chunks[0].width.saturating_sub(pw));
        let lw = chunks[0].width.saturating_sub(pw + gap);
        let ga = (gap > 0).then(|| Rect { x: chunks[0].x.saturating_add(lw), y: chunks[0].y, width: gap, height: chunks[0].height });
        let da = Rect { x: chunks[0].x.saturating_add(lw + gap), y: chunks[0].y, width: pw, height: chunks[0].height };
        (lw, ga, Some(da))
    } else { (chunks[0].width, None, None) };

    draw_transcript(frame, Rect { width: left_w, ..chunks[0] }, ui, detail_area.is_some());
    if let Some(ga) = gap_area { frame.render_widget(Clear, ga); }
    if let Some(da) = detail_area { detail::draw(frame, da, ui); }

    draw_rule(frame, chunks[2], ui.palette);
    if let Some(p) = &ui.pending_approval {
        draw_approval(frame, chunks[3], p, ui.approval_idx, ui);
        ui.input_cursor = None;
    } else if cand_lines > 0 {
        let parts = Layout::vertical([Constraint::Length(composer_h), Constraint::Length(cand_lines)]).split(chunks[3]);
        draw_composer(frame, parts[0], &composer);
        super::candidates::draw(frame, parts[1], ui);
        ui.input_cursor = Some((parts[0].x.saturating_add(caret.0), parts[0].y.saturating_add(caret.1)));
    } else {
        draw_composer(frame, chunks[3], &composer);
        ui.input_cursor = Some((chunks[3].x.saturating_add(caret.0), chunks[3].y.saturating_add(caret.1)));
    }
    draw_rule(frame, chunks[4], ui.palette);
    draw_footer_hint(frame, chunks[5], ui);
}

/// 权限弹窗融入两线框后的固定高度：标题 + 命令/路径 + 空 1 行 + 3 个选项（A/B/C）。
const APPROVAL_BOX_H: u16 = 6;

const APPROVAL_OPTIONS: [(&str, &str); 3] = [
    ("允许一次", "仅本次放行"),
    ("本会话都允许", "本会话不再询问同类操作"),
    ("拒绝", "取消这次执行"),
];

/// 变更类工具的确认弹窗（融入两线框内，上方空 `CHOICE_TOP_GAP` 行，选项与 `@`/`#` 列表共用 `row_line`）：
/// 无快捷键提示，用 `↑`/`↓` 选择、`Enter` 确认（`Esc` 拒绝）。
fn draw_approval(frame: &mut Frame, area: Rect, p: &crate::approval::Prompt, selected: usize, ui: &UiState) {
    if area.height == 0 { return; }
    let palette = ui.palette;
    let width = area.width as usize;
    let indent = UnicodeWidthStr::width(PROMPT).min(width);
    let inner_w = width.saturating_sub(indent);
    let title = Style::default().fg(palette.self_corner).add_modifier(Modifier::BOLD);
    let detail = Style::default().fg(palette.dim);
    let flat = p.detail.lines().collect::<Vec<_>>().join(" ");
    let cands: Vec<super::candidates::Candidate> = APPROVAL_OPTIONS
        .iter()
        .enumerate()
        .map(|(i, (label, desc))| super::candidates::Candidate {
            label: format!("{}{label}", super::candidates::choice_prefix(i)),
            detail: (*desc).to_string(),
            insert: String::new(),
        })
        .collect();
    let col = cands.iter().map(|c| UnicodeWidthStr::width(c.label.as_str())).max().unwrap_or(0);
    let pad = " ".repeat(indent);
    let mut lines = vec![
        Line::from(vec![Span::raw(pad.clone()), Span::styled(super::paint::fit(&p.title, inner_w), title)]),
        Line::from(vec![Span::raw(pad), Span::styled(super::paint::fit(&flat, inner_w), detail)]),
        Line::default(),
    ];
    for (i, c) in cands.iter().enumerate() {
        lines.push(super::candidates::row_line(c, i == selected, col, indent, width, ui));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// 底栏状态带相邻两项之间的空列数（右端另留 1 格边距）。
const FOOTER_GAP: u16 = 2;

/// 底栏：右下角只放版本号（有更新时带 `↑` 染主题色 + 粗体，整段可点 `UiState.update_hit`）；
/// 其余全贴左成组，从左到右为：工作目录（家目录缩成 `~`，放不下保留尾部）、会话累计 token（`93.2K`）、
/// 后台作业徽标（`后台 N`，在跑才画）、通知徽标（按来源分档数挂着的条数，如 `dws 1 · goal 2`，可点 `notice_hit`）——
/// 相邻两项隔 `FOOTER_GAP` 列（文案本身不带尾空格，间距只在这里给），放不下时先裁目录，再整项略过。
/// 输入区与对话流不放仪表，那里只留内容与两线框。
fn draw_footer_hint(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    let palette = ui.palette;
    // 有更新时带 `↑` 记号，一眼看得出能点。
    let version = if ui.update_available { format!("↑ {}", footer_version()) } else { footer_version() };
    let vw = UnicodeWidthStr::width(version.as_str()) as u16;
    ui.notice_hit = None;
    ui.jobs_hit = None;
    ui.update_hit = None;
    if area.width <= vw { return; }
    // 右端留 1 格边距：版本号独占右下角，不贴屏边。
    let right = Rect { x: area.x + area.width - vw - 1, y: area.y, width: vw, height: area.height };
    let vstyle = if ui.update_available { Style::default().fg(palette.accent).add_modifier(Modifier::BOLD) } else { Style::default().fg(palette.dim) };
    frame.render_widget(Paragraph::new(Line::from(Span::styled(version, vstyle))), right);
    if ui.update_available { ui.update_hit = Some((right.y, right.x, right.x + vw)); }

    // 左侧可用总宽：左留 1 格、右端版本号占 vw + 1、与版本号之间至少留 1 格。
    let left_budget = area.width.saturating_sub(vw + 1).saturating_sub(2);
    if left_budget == 0 { return; }

    // 先算左侧非目录状态项（按优先级保住）：token、后台、通知。
    let token = footer_tokens(ui);
    let tw = UnicodeWidthStr::width(token.as_str()) as u16;
    let jbadge = if ui.jobs_running > 0 { format!("后台 {}", ui.jobs_running) } else { String::new() };
    let jw = UnicodeWidthStr::width(jbadge.as_str()) as u16;
    let badge = crate::notify::badge(&ui.notices);
    let bw = UnicodeWidthStr::width(badge.as_str()) as u16;

    let mut status_w = 0u16;
    let show_token = tw > 0 && status_w + tw <= left_budget;
    if show_token { status_w += tw; }
    let show_jobs = jw > 0 && status_w + if status_w > 0 { FOOTER_GAP } else { 0 } + jw <= left_budget;
    if show_jobs { status_w += if status_w > 0 { FOOTER_GAP } else { 0 } + jw; }
    let show_badge = bw > 0 && status_w + if status_w > 0 { FOOTER_GAP } else { 0 } + bw <= left_budget;
    if show_badge { status_w += if status_w > 0 { FOOTER_GAP } else { 0 } + bw; }

    // 剩余宽度给工作目录（若后面还有状态项，要留出一段 FOOTER_GAP）。
    let cwd_room = if status_w == 0 {
        left_budget as usize
    } else {
        left_budget.saturating_sub(status_w + FOOTER_GAP) as usize
    };
    let label = cwd_fit(&ui.cwd_label, cwd_room);
    let mut x = area.x + 1;
    let mut need_gap = false;
    if !label.is_empty() {
        let lw = UnicodeWidthStr::width(label.as_str()) as u16;
        let rect = Rect { x, y: area.y, width: lw, height: area.height };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(label, Style::default().fg(palette.dim)))), rect);
        x += lw;
        need_gap = true;
    }
    if show_token {
        if need_gap { x += FOOTER_GAP; }
        let ctx = ui.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens;
        let fg = if ctx >= CONTEXT_WARN_TOKENS { palette.err } else if token_hot(ui) { palette.accent } else { palette.dim };
        let style = Style::default().fg(fg).add_modifier(Modifier::BOLD);
        let rect = Rect { x, y: area.y, width: tw, height: area.height };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(token, style))), rect);
        x += tw;
        need_gap = true;
    }
    if show_jobs {
        if need_gap { x += FOOTER_GAP; }
        let style = Style::default().fg(palette.accent).add_modifier(Modifier::BOLD);
        let rect = Rect { x, y: area.y, width: jw, height: area.height };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(jbadge, style))), rect);
        ui.jobs_hit = Some((area.y, rect.x, rect.x + jw));
        x += jw;
        need_gap = true;
    }
    if show_badge {
        if need_gap { x += FOOTER_GAP; }
        let style = Style::default().fg(palette.accent).add_modifier(Modifier::BOLD);
        let rect = Rect { x, y: area.y, width: bw, height: area.height };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(badge, style))), rect);
        ui.notice_hit = Some((area.y, rect.x, rect.x + bw));
    }
}

/// 底栏状态带上的会话上下文 token 文案：`93.2K`（不带尾空格，间隔由 `FOOTER_GAP` 统一给）；还没调过模型时为空串。
/// 数字取 `Stats.context_tokens`（最近一次模型调用的输入 token＝当次上下文长度，与 magpie 同口径；
/// 压缩发起与压完时由 `compact` 的本地粗估改写，下一次调用回来再用实报值覆盖）；
/// 新值到达时从当前显示值缓动过去（ease-out，≈400ms），每帧按此刻的中间值画。
fn footer_tokens(ui: &mut UiState) -> String {
    let target = { let s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens };
    if target == 0 { ui.token_anim = None; return String::new(); }
    let now = Instant::now();
    let shown = match ui.token_anim {
        None => { ui.token_anim = Some(TokenAnim { from: 0, to: target, started: now }); 0 }
        Some(a) if a.to != target => {
            let from = token_anim_value(&a, now);
            ui.token_anim = Some(TokenAnim { from, to: target, started: now });
            from
        }
        Some(a) => token_anim_value(&a, now),
    };
    format_tokens(shown)
}

/// 底栏 token 此刻是否该亮主题色：这一轮还在跑（回车那一帧就亮）／正在压缩上下文（`/compact` 发起就亮）／
/// 数字还在缓动／数字停下（或压缩落位）后的保持期内；其余时间落回 `dim`。
/// 重启带回来的值（`from == to`）不算变化，不亮。
fn token_hot(ui: &UiState) -> bool {
    ui.running
        || ui.compact_running
        || ui.token_glow_until.is_some_and(|t| Instant::now() < t)
        || (ui.token_anim_running() && ui.token_anim.is_some_and(|a| a.from != a.to))
}

/// 动画在 `now` 这一刻的显示值：ease-out（快起慢停），到点就对齐 `to`。
fn token_anim_value(a: &TokenAnim, now: Instant) -> u64 {
    let t = (now.saturating_duration_since(a.started).as_millis() as f64 / TOKEN_ANIM_MS as f64).min(1.0);
    let e = 1.0 - (1.0 - t) * (1.0 - t);
    (a.from as f64 + (a.to as f64 - a.from as f64) * e).round() as u64
}

/// 目录名放不下时保留尾部（叶子目录才认得出），前面补 `…`；截断点落在段名中间就整段丢掉。
fn cwd_fit(label: &str, max: usize) -> String {
    if max == 0 { return String::new(); }
    if UnicodeWidthStr::width(label) <= max { return label.to_string(); }
    let chars: Vec<char> = label.chars().collect();
    let (mut i, mut w) = (chars.len(), 0usize);
    while i > 0 {
        let cw = UnicodeWidthChar::width(chars[i - 1]).unwrap_or(0).max(1);
        if w + cw > max.saturating_sub(1) { break; }
        w += cw; i -= 1;
    }
    if i > 0 && chars[i] != '/' && let Some(off) = chars[i..].iter().position(|c| *c == '/') { i += off; }
    format!("…{}", chars[i..].iter().collect::<String>())
}

fn draw_rule(frame: &mut Frame, area: Rect, palette: Palette) {
    frame.render_widget(Paragraph::new(Line::styled("─".repeat(area.width as usize), Style::default().fg(palette.rule))), area);
}

/// token 总数缩写：`999` / `120.0K` / `1.5M`。
fn format_tokens(n: u64) -> String {
    if n < 1_000 { n.to_string() }
    else if n < 1_000_000 { format!("{:.1}K", n as f64 / 1_000.0) }
    else { format!("{:.1}M", n as f64 / 1_000_000.0) }
}

/// 对话流顶部留白：内容最前面的一行空行，**不是视口留白**——不占掉正文的可用高度，
/// 跟着正文一起滚（滚上去就滚走，滚动后顶行就是正文，不形成固定边界）；
/// 内容不够一屏或滚到最顶端时，正文才不贴顶（欢迎态、只剩一条提示同理）。
const TRANSCRIPT_TOP_BLANK: usize = 1;

fn draw_transcript(frame: &mut Frame, area: Rect, ui: &mut UiState, backdrop: bool) {
    ui.link_hits.clear();
    if area.is_empty() { return; }
    let width = (area.width.saturating_sub(SCROLLBAR_RESERVE) as usize).max(12);
    let view_h = area.height as usize;

    let mut cache = std::mem::take(&mut ui.transcript_cache); cache.prepare(width);
    // 开头这块空行算进内容里（参与滚动，计入 total）。
    let mut blocks: Vec<BlockRef> = vec![BlockRef::Owned(vec![RenderLine::default(); TRANSCRIPT_TOP_BLANK])];
    let mut total = TRANSCRIPT_TOP_BLANK;
    // 同一回合的多段回复合成一组（只首段带名字），流式续段沿用同一套。
    let mut groups = reply_groups(&ui.entries, ui.running);
    let live_idx = groups.iter().position(|g| g.choices_live);
    let new_choices = live_idx
        .and_then(|i| match &ui.entries[i] { Entry::Assistant { text } => Some(markdown::extract_choices(text)), _ => None })
        .unwrap_or_default();
    if new_choices != ui.live_choices {
        ui.live_choices = new_choices;
        ui.choice_idx = 0;
    } else if !ui.live_choices.is_empty() {
        ui.choice_idx = ui.choice_idx.min(ui.live_choices.len() - 1);
    }
    if let Some(i) = live_idx && !ui.live_choices.is_empty() {
        groups[i].choice_sel = Some(ui.choice_idx);
    }

    if ui.entries.is_empty() && !ui.running {
        // 顶行空白由开头那个空行块给，欢迎行不再自带空行（否则空会话空两行）。
        let welcome = vec![Line::styled(format!("  {} · {}", crate::agent_name(), ui.model_name), Style::default().fg(ui.palette.dim))];
        total += welcome.len(); blocks.push(BlockRef::Owned(welcome.into_iter().map(RenderLine::from).collect()));
    } else {
        let p = ui.palette;
        let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));
        let tail_group = groups.last().copied().unwrap_or_default();

        // 工具动作不落行：只在末尾的「正在 xxx」里现形（与正文首字对齐，无前缀）。
        for i in 0..ui.entries.len() {
            if matches!(ui.entries[i], Entry::Tool { .. }) { continue; }
            let mark = groups.get(i).copied().unwrap_or_default();
            if cache.get(i, mark).is_none() {
                let block = match &ui.entries[i] {
                    Entry::User { text } => {
                        let mut b: Vec<RenderLine> = Vec::new();
                        // 一轮对话的第一句（用户提问）也用二档正文色：不再抢一档白粗的位置。
                        // 贴图占位 `[图片 <文件名>]` 染成链接（点开 = 预览.app）；图已不在就还是普通文字。
                        let spans = user_bubble_spans(ui, text, &p, clipboard_dir().as_deref());
                        b.extend(markdown::wrap_link_lines(spans, bubble_cap, 0).into_iter()
                            .map(|mut line| { line.line = line.line.right_aligned(); line }));
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Assistant { text } => {
                        let mut b: Vec<RenderLine> = Vec::new();
                        // 合并组内只有首段带发言名（`manas`），其余段直接接着写；不再挂时间。
                        if !mark.grouped || mark.named {
                            b.push(Line::from(Span::styled(crate::agent_name(), Style::default().fg(p.peer).add_modifier(Modifier::BOLD))).into());
                        }
                        let chosen = mark.chosen_reply.and_then(|u| match ui.entries.get(u) {
                            Some(Entry::User { text }) => Some(text.trim()),
                            _ => None,
                        });
                        b.extend(render_assistant_body(ui, text, width, mark.choices_live, chosen, mark.choice_sel));
                        // 回话下方空几行：只有单段回复（一段带发言名）才空 REPLY_TAIL_BLANKS 行；
                        // 折叠成一个回合的多段回复（grouped）之间仍只空 1 行（用户 01-01 定）。
                        let tail = if mark.grouped { 1 } else { REPLY_TAIL_BLANKS };
                        for _ in 0..tail { b.push(RenderLine::default()); }
                        b
                    }
                    Entry::System { text } | Entry::Hint { text } => {
                        let mut row = vec![LinkSpan::raw(BODY_INDENT)];
                        row.extend(markdown::inline(ui, text, Style::default().fg(p.dim)));
                        let mut b = markdown::wrap_link_lines(row, width, BODY_INDENT.len());
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Error { text } => {
                        let mut row = vec![LinkSpan::raw(BODY_INDENT), LinkSpan::styled("✗ ", Style::default().fg(p.err))];
                        row.extend(markdown::inline(ui, text, Style::default().fg(p.err)));
                        let mut b = markdown::wrap_link_lines(row, width, BODY_INDENT.len() + 2);
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Tool { .. } => unreachable!(),
                };
                cache.set(i, mark, block);
            }
            total += cache.get(i, mark).map_or(0, <[RenderLine]>::len);
            blocks.push(BlockRef::Cached(i));
        }

        if !ui.streaming.is_empty() {
            let split = stream_split_at(&ui.streaming);
            let stream_grouped = tail_group.grouped;
            if split < cache.stream_prefix_len || cache.stream_prefix_grouped != stream_grouped { cache.clear_stream(); }
            if split > cache.stream_prefix_len {
                let mut prefix = render_assistant_body(ui, &ui.streaming[..split], width, false, None, None);
                prefix.push(RenderLine::default());
                cache.stream_prefix_len = split;
                cache.stream_prefix_grouped = stream_grouped;
                cache.stream_prefix_lines = prefix;
            }
            let mut stream = Vec::with_capacity(1 + cache.stream_prefix_lines.len() + 8);
            if !stream_grouped { stream.push(Line::from(Span::styled(crate::agent_name(), Style::default().fg(p.peer).add_modifier(Modifier::BOLD))).into()); }
            stream.extend(cache.stream_prefix_lines.iter().cloned());
            stream.extend(render_assistant_body(ui, &ui.streaming[cache.stream_prefix_len..], width, false, None, None));
            // 与已完成的助手消息一样，在正文和状态提示之间保留一个空行。
            if ui.running { stream.push(RenderLine::default()); }
            total += stream.len();
            blocks.push(BlockRef::Owned(stream));
        } else if cache.stream_prefix_len > 0 {
            cache.clear_stream();
        }
        if ui.running {
            let open_subs: Vec<&str> = ui.entries.iter().filter_map(|e| match e {
                Entry::Tool { name, hint, done: false, .. } if name == "subagent" => Some(hint.as_str()),
                _ => None,
            }).collect();
            if open_subs.len() >= 2 {
                let secs = ui.active_since.map(|t| t.elapsed().as_secs()).filter(|s| *s >= 2).map(|s| format!("（{s}s）")).unwrap_or_default();
                let mut lines = Vec::with_capacity(1 + open_subs.len());
                let mut spans = vec![Span::raw(BODY_INDENT)];
                spans.extend(spotlight_spans(&p, &format!("正在并行 {} 个子代理{secs}", open_subs.len())));
                lines.push(Line::from(spans).into());
                for hint in open_subs {
                    let label = if hint.is_empty() { "    · 子代理执行中".to_string() } else { format!("    · {hint}") };
                    lines.push(RenderLine::from(Line::styled(super::paint::fit(&label, width), Style::default().fg(p.dim))));
                }
                total += lines.len();
                blocks.push(BlockRef::Owned(lines));
            } else {
                let active = ui.entries.iter().rev().find_map(|e| match e {
                    Entry::Tool { name, hint, done: false, .. } => Some((name.as_str(), hint.as_str())),
                    _ => None,
                });
                let state_elapsed = if active.is_none() && !ui.reasoning_summary.is_empty() {
                    ui.reasoning_last_at.map(|t| t.elapsed())
                } else {
                    ui.active_since.map(|t| t.elapsed())
                };
                let mut spans = vec![Span::raw(BODY_INDENT)];
                spans.extend(spotlight_spans(&p, &status_text(active, !ui.streaming.is_empty(), state_elapsed, &ui.reasoning_summary)));
                let lines = wrapped_lines(wrap_lines(spans, width, BODY_INDENT.len()));
                total += lines.len();
                blocks.push(BlockRef::Owned(lines));
            }
        }
    }

    // 尾部的空白行（回复下方的留白）只算视口余量，不参与滚动：不然屏幕矮时正文会被顶出去。
    let mut tail_blank = 0usize;
    'blocks: for block in blocks.iter().rev() {
        let slice: &[RenderLine] = match block {
            BlockRef::Cached(idx) => {
                let mark = groups.get(*idx).copied().unwrap_or_default();
                cache.get(*idx, mark).unwrap_or(&[])
            }
            BlockRef::Owned(lines) => lines,
        };
        for line in slice.iter().rev() {
            let blank = line.web.is_empty() && line.line.spans.iter().all(|s| s.content.trim().is_empty());
            if blank { tail_blank += 1; } else { break 'blocks; }
        }
    }
    let max_scroll = total.saturating_sub(tail_blank).saturating_sub(view_h);
    ui.scroll_max = max_scroll; // 滚轮在边界时拿它判“已经滚不动”（见 `handle_mouse`）
    ui.scroll_from_bottom = ui.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(ui.scroll_from_bottom); let bottom = top + view_h;
    let body_area = Rect { width: area.width.saturating_sub(SCROLLBAR_RESERVE), ..area };
    // 打开面板那一刻记下历史边界：只把之前的会话渲染成骨架屏，之后的新对话（含流式输出）正常显示。
    let skeleton_cutoff = if backdrop {
        *ui.panel.opened_at_entry.get_or_insert(ui.entries.len())
    } else {
        ui.panel.opened_at_entry = None;
        0
    };
    let mut visible = Vec::with_capacity(view_h); let mut wrapped = Vec::with_capacity(view_h); let mut cursor = 0usize;
    let mut prev_skeleton_bar = false;
    let mut saw_skeleton_bar = false;
    let mut drew_skeleton_divider = false;
    let mut turns_below = 0usize; // 视口下方还藏着多少轮（Entry::User 开头的块）
    for block in blocks {
        let slice: &[RenderLine] = match &block {
            BlockRef::Cached(idx) => {
                let mark = groups.get(*idx).copied().unwrap_or_default();
                cache.get(*idx, mark).unwrap_or(&[])
            }
            BlockRef::Owned(lines) => lines,
        };
        let end = cursor + slice.len();
        if cursor >= bottom && matches!(&block, BlockRef::Cached(idx) if matches!(ui.entries[*idx], Entry::User { .. })) { turns_below += 1; }
        let is_skeleton = backdrop && matches!(&block, BlockRef::Cached(idx) if *idx < skeleton_cutoff);
        if end > top && cursor < bottom {
            let lo = top.saturating_sub(cursor);
            let hi = (bottom - cursor).min(slice.len());
            for line in &slice[lo..hi] {
                if is_skeleton {
                    let is_bar = line.line.spans.iter().any(|s| !s.content.trim().is_empty());
                    if is_bar {
                        // 骨架屏行与行之间多隔 1 行空白。
                        if prev_skeleton_bar {
                            visible.push(Line::default());
                            wrapped.push(false);
                        }
                        let mut row = line.line.clone();
                        row.spans = skeleton_spans(row.spans, &ui.palette);
                        visible.push(row);
                        wrapped.push(line.wrapped);
                        prev_skeleton_bar = true;
                        saw_skeleton_bar = true;
                    } else if prev_skeleton_bar {
                        // 段落空行：隔开 2 行空白。
                        visible.push(Line::default());
                        visible.push(Line::default());
                        wrapped.push(false);
                        wrapped.push(false);
                        prev_skeleton_bar = false;
                    } else {
                        visible.push(Line::default());
                        wrapped.push(false);
                    }
                    continue;
                }
                if saw_skeleton_bar && !drew_skeleton_divider {
                    push_skeleton_divider(&mut visible, &mut wrapped, body_area.width as usize, &ui.palette);
                    drew_skeleton_divider = true;
                }
                prev_skeleton_bar = false;
                let row = line.line.clone();
                line_hits(line, &ui.palette, body_area, visible.len(), None, &ui.cwd, &mut ui.link_hits);
                visible.push(row);
                wrapped.push(line.wrapped);
            }
        }
        cursor = end;
    }
    if saw_skeleton_bar && !drew_skeleton_divider {
        push_skeleton_divider(&mut visible, &mut wrapped, body_area.width as usize, &ui.palette);
    }
    // 骨架屏多插的空行如果超出视口高度，从头部裁掉，保证底部新发消息与新回复永远完整可见。
    if visible.len() > view_h {
        let drop_head = visible.len() - view_h;
        visible.drain(..drop_head);
        wrapped.drain(..drop_head);
        ui.link_hits.retain_mut(|h| {
            if (h.row as usize) < drop_head { return false; }
            h.row -= drop_head as u16;
            true
        });
    }
    ui.transcript_cache = cache;

    // 鼠标选中/复制都基于屏上这几行（含右对齐偏移与折行延续标记）。
    let running = ui.running;
    ui.select.observe(body_area, &visible, &wrapped, running);
    ui.select.paint(&mut visible, &ui.palette);
    frame.render_widget(Paragraph::new(visible), body_area);
    scrollbar_always(frame, area, total, top, &ui.palette);
    draw_jump_latest(frame, area, ui, turns_below);
}

/// 滚离底部时底部居中浮一个「↓」按钮（Copilot 式）：按钮本体一行（accent 底色+黑箭头，不与 `code_bg` 撞色），
/// 四周用背景色空白包一圈——上 2 行、下 1 行（贴底就空这一行）、左右各 3 列。
/// 永远最后画（优先级最高）：底下是带底色内容（行内代码、选中高亮）时整块盖掉，四周空白显式抹回终端默认背景。
const JUMP_LABEL: &str = "    ↓    ";
const JUMP_TOP: u16 = 2;
const JUMP_H: u16 = JUMP_TOP + 2; // 上空白 ×2 + 按钮行 + 下空白 ×1
/// 视口下方至少藏着这么多轮（`Entry::User`）才浮「↓」：刚滚一下不挡内容。
const JUMP_MIN_TURNS: usize = 10;
fn draw_jump_latest(frame: &mut Frame, area: Rect, ui: &mut UiState, turns_below: usize) {
    ui.jump_hit = None;
    if turns_below < JUMP_MIN_TURNS { return; }
    let w = UnicodeWidthStr::width(JUMP_LABEL) as u16;
    let pad_x = 3u16;
    let bw = w + pad_x * 2;
    if area.width <= bw + 2 || area.height <= JUMP_H { return; }
    let x = area.x + (area.width - bw) / 2;
    let y = area.y + area.height - JUMP_H; // 贴底：块的下留白行就是底部空的那一行
    let clear = Style::default().bg(Color::Reset); // 四周空白统一抹回终端默认背景，不看底下有没有底色
    let blank = || Line::from(Span::styled(" ".repeat(bw as usize), clear));
    let label = Style::default().bg(ui.palette.accent).fg(ui.palette.ink).add_modifier(Modifier::BOLD);
    let mid = Line::from(vec![Span::styled(" ".repeat(pad_x as usize), clear), Span::styled(JUMP_LABEL, label), Span::styled(" ".repeat(pad_x as usize), clear)]);
    let mut lines = vec![blank(), blank()];
    lines.push(mid);
    lines.push(blank());
    frame.render_widget(Paragraph::new(lines), Rect { x, y, width: bw, height: JUMP_H });
    ui.jump_hit = Some((y, y + JUMP_H, x, x + bw));
}

/// 历史分隔线的上下留白：上方严格 2 行、下方严格 10 行。
const SKELETON_DIVIDER_TOP: usize = 2;
const SKELETON_DIVIDER_BOTTOM: usize = 10;

/// 写入历史分隔线：先把末尾空行补齐到 `SKELETON_DIVIDER_TOP` 行，再画居中分隔线，下方留 `SKELETON_DIVIDER_BOTTOM` 行。
fn push_skeleton_divider(visible: &mut Vec<Line<'static>>, wrapped: &mut Vec<bool>, width: usize, palette: &Palette) {
    let trailing = visible
        .iter()
        .rev()
        .take_while(|l| l.spans.is_empty() || l.spans.iter().all(|s| s.style.bg.is_none() && s.content.trim().is_empty()))
        .count();
    for _ in trailing..SKELETON_DIVIDER_TOP {
        visible.push(Line::default());
        wrapped.push(false);
    }
    visible.push(skeleton_divider_line(width, palette));
    wrapped.push(false);
    for _ in 0..SKELETON_DIVIDER_BOTTOM {
        visible.push(Line::default());
        wrapped.push(false);
    }
}

/// 骨架屏与新对话之间的克制分隔线：明确告诉用户「以上是历史、下面随时可继续输入或 Esc 展开」。
/// 横线用比 `dim` 更弱的 `code_bg`，避免连续实线视觉上压过文字。
fn skeleton_divider_line(width: usize, palette: &Palette) -> Line<'static> {
    let label = " 以上为历史对话 · Esc 返回 ";
    let lw = UnicodeWidthStr::width(label);
    let side_pad = width.saturating_sub(lw).saturating_sub(2);
    let left_len = (side_pad / 2).min(12);
    let right_len = (side_pad.saturating_sub(side_pad / 2)).min(12);
    let line_st = Style::default().fg(palette.code_bg);
    let text_st = Style::default().fg(palette.dim);
    if left_len >= 2 && right_len >= 2 {
        Line::from(vec![
            Span::styled("─".repeat(left_len), line_st),
            Span::styled(label, text_st),
            Span::styled("─".repeat(right_len), line_st),
        ]).centered()
    } else {
        Line::from(Span::styled(super::paint::fit(label.trim(), width.saturating_sub(2)), text_st)).centered()
    }
}

/// 右侧面板展开时左侧骨架屏色块：统一用比 `dim` 更弱化的柔和深灰 `code_bg`（`fg == bg`），退到背景里不抢焦点。
fn backdrop_style(_style: Style, palette: &Palette) -> Style {
    Style::default().fg(palette.code_bg).bg(palette.code_bg)
}

/// 把一行转成一条连贯的骨架屏色条：只保留行首缩进与行尾留白为透明，
/// 从第一个非空白字符到最后一个非空白字符连续填充同一深灰（中间空格不断开）。
fn skeleton_spans(spans: Vec<Span<'static>>, palette: &Palette) -> Vec<Span<'static>> {
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    let Some(first) = text.char_indices().find(|(_, c)| !c.is_whitespace()).map(|(i, _)| i) else {
        return spans;
    };
    let last_end = text
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(text.len());
    let block = backdrop_style(Style::default(), palette);
    let mut out = Vec::with_capacity(3);
    if first > 0 {
        out.push(Span::raw(text[..first].to_string()));
    }
    let bar_w = UnicodeWidthStr::width(&text[first..last_end]);
    out.push(Span::styled(" ".repeat(bar_w), block));
    if last_end < text.len() {
        out.push(Span::raw(text[last_end..].to_string()));
    }
    out
}

fn stream_split_at(text: &str) -> usize {
    let (mut in_fence, mut off, mut last, mut prev_empty) = (false, 0usize, 0usize, false);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") { in_fence = !in_fence; }
        let empty = line.trim().is_empty() && line.ends_with('\n');
        if !in_fence && empty && !prev_empty { last = off + line.len(); }
        prev_empty = empty;
        off += line.len();
    }
    last
}

/// 末尾那一行状态：正在跑的工具有名字与参数（跑完就消失，不落行），否则是思考/回复中。
/// 长命令（如构建）期间把已跑秒数写出来，等的人至少知道在等什么、等多久。
fn human_action(name: &str) -> Option<&'static str> {
    match name {
        "web_search" => Some("联网搜索"),
        "web_fetch" => Some("阅读网页"),
        "subagent" => Some("子代理"),
        "job_output" => Some("查看后台"),
        "job_kill" => Some("停止后台"),
        "manas__note_read" | "manas__note_list" | "manas__note_search" => Some("查笔记"),
        "manas__note_write" => Some("写笔记"),
        "manas__task_list" | "manas__task_get" | "manas__task_pull" => Some("查任务"),
        "manas__task_create" | "manas__task_update" | "manas__task_add_node" => Some("改任务"),
        "manas__goal_list" | "manas__goal_get" | "manas__goal_eligible" => Some("查目标"),
        "manas__goal_create" | "manas__goal_update" => Some("改目标"),
        "manas__dict_list" | "manas__dict_get" | "manas__dict_search" => Some("查术语"),
        _ => None,
    }
}

/// 从 shell 命令行里提取人话短摘要：跳过前置 `cd`/`env`/`timeout` 和纯开关（`-B`/`-rn`/`--all-targets`），
/// 跑本地脚本时直接提脚本文件名（`checks.py`、`gate.sh`），路径参数只留最后一段文件名，最多 3 词。
fn shell_summary(raw: &str) -> String {
    let first_line = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    for seg in first_line.split("&&").flat_map(|s| s.split(';')) {
        let main_part = seg.split('|').next().unwrap_or("").trim();
        let mut toks = main_part.split_whitespace().peekable();
        let Some(&head) = toks.peek() else { continue };
        if matches!(head, "cd" | "export" | "set" | "unset") { continue; }
        while let Some(&t) = toks.peek() {
            if t == "env" {
                toks.next();
                while toks.peek().is_some_and(|x| x.starts_with('-')) {
                    let f = toks.next().unwrap_or("");
                    if f == "-u" { let _ = toks.next(); }
                }
            } else if t == "timeout" {
                toks.next();
                while toks.peek().is_some_and(|x| x.starts_with('-')) { let _ = toks.next(); }
                let _ = toks.next(); // 秒数
            } else if t.contains('=') && !t.starts_with('-') && !t.starts_with('/') {
                toks.next();
            } else {
                break;
            }
        }
        let Some(cmd_raw) = toks.next() else { continue };
        let cmd = cmd_raw.rsplit('/').next().unwrap_or(cmd_raw);
        if cmd.is_empty() { continue; }
        let mut args: Vec<String> = Vec::new();
        let mut skip_next = false;
        for tok in toks {
            if tok.starts_with('>') || tok.starts_with('<') || tok.starts_with("2>") || tok.starts_with("1>") || tok == "&" { break; }
            if tok.starts_with("<<") { break; }
            if skip_next { skip_next = false; continue; }
            let clean = tok.trim_matches(|c| c == '"' || c == '\'');
            if clean.starts_with('-') {
                if matches!(clean, "-m" | "-c" | "-C" | "-n" | "-d" | "-p" | "-f" | "--base-id" | "--table-id" | "--records" | "--cwd") { skip_next = true; }
                continue;
            }
            let tail = if clean.contains('/') && !clean.starts_with("http://") && !clean.starts_with("https://") {
                clean.rsplit('/').next().unwrap_or(clean)
            } else { clean };
            let short: String = if tail.chars().count() > 28 { format!("{}…", tail.chars().take(27).collect::<String>()) } else { tail.to_string() };
            if !short.is_empty() { args.push(short); }
            if args.len() >= 2 { break; }
        }
        let is_runner = matches!(cmd, "python3" | "python" | "sh" | "bash" | "node");
        if is_runner && let Some(first) = args.first()
            && (first.ends_with(".py") || first.ends_with(".sh") || first.ends_with(".js") || first.ends_with(".ts"))
        {
            return args.join(" ");
        }
        let mut out = vec![cmd.to_string()];
        out.extend(args);
        return out.join(" ");
    }
    String::new()
}

fn status_text(active: Option<(&str, &str)>, streaming: bool, elapsed: Option<Duration>, reasoning: &str) -> String {
    match active {
        Some(("shell", hint)) => {
            let secs = elapsed.map(|d| d.as_secs()).filter(|s| *s >= 5).map(|s| format!("  {s}s")).unwrap_or_default();
            let summary = shell_summary(hint);
            let main = if summary.is_empty() { "正在执行 shell".into() } else { format!("正在执行 {summary}") };
            format!("{main}{secs}")
        }
        Some((name, hint)) => {
            let secs = elapsed.map(|d| d.as_secs()).filter(|s| *s >= 5).map(|s| format!("  {s}s")).unwrap_or_default();
            let prefix = match human_action(name) {
                Some(label) => format!("正在{label}"),
                None => format!("正在 {name}"),
            };
            let main = if hint.is_empty() { prefix } else { format!("{prefix}：{hint}") };
            format!("{main}{secs}")
        }
        None if streaming => "正在回复…".into(),
        None => {
            let secs = elapsed.map(|d| d.as_secs()).filter(|s| *s >= 5).map(|s| format!("  {s}s")).unwrap_or_default();
            let main = if reasoning.is_empty() { "正在琢磨".into() } else { reasoning.to_string() };
            format!("{main}{secs}")
        }
    }
}

/// Spotlight sweep: 80ms per cell, bright core sweeps left-to-right across the text.
fn spotlight_spans(palette: &Palette, text: &str) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let period = chars.len() + 8;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let center = ((ms / 80) as usize % period.max(1)) as isize - 4;
    let mut out: Vec<(Color, String)> = Vec::new();
    for (i, ch) in chars.iter().enumerate() {
        let color = match (i as isize - center).unsigned_abs() {
            0 | 1 => palette.self_corner,
            2 => palette.body,
            _ => palette.dim,
        };
        match out.last_mut() {
            Some((c, s)) if *c == color => s.push(*ch),
            _ => out.push((color, ch.to_string())),
        }
    }
    out.into_iter().map(|(color, s)| Span::styled(s, Style::default().fg(color))).collect()
}

/// 同一回合里 rumi 的正文和工具行是连着的多段：出现 ≥2 段正文时并成一组，
/// 只首段带发言名，其余段（含中间的工具行）直接接着排（不再画连接线）；不显示消息时间。
/// `tail_running`：回合还在跑时，末尾那条已有正文的 run 立即按合并渲染（流式续段不闪标题）。
fn reply_groups(entries: &[Entry], tail_running: bool) -> Vec<Group> {
    let mut out = vec![Group::default(); entries.len()];
    let mut k = 0usize;
    // 插话（运行中追加的输入）不新起一轮：插话那行用户消息、紧随的「已插话」提示都算在这一组里，
    // 后面接的正文不再重复带发言名（用户 01-01 定：追问那一轮内只展示一个人名）。
    let is_steer = |i: usize| match &entries[i] {
        Entry::User { .. } => matches!(entries.get(i + 1), Some(Entry::Hint { text }) if text == super::app::STEER_HINT),
        Entry::Hint { text } => text == super::app::STEER_HINT,
        _ => false,
    };
    let is_part = |i: usize| is_steer(i) || matches!(entries[i], Entry::Assistant { .. } | Entry::Tool { .. });
    while k < entries.len() {
        if !is_part(k) { k += 1; continue; }
        let start = k;
        while k < entries.len() && is_part(k) { k += 1; }
        let texts = entries[start..k].iter().filter(|e| matches!(e, Entry::Assistant { .. })).count();
        let merged = texts >= 2 || (texts >= 1 && k == entries.len() && tail_running);
        if !merged { continue; }
        let mut head = true;
        for i in start..k {
            let text = matches!(entries[i], Entry::Assistant { .. });
            out[i] = Group { grouped: true, named: text && head, ..Default::default() };
            if text { head = false; }
        }
    }
    // 选项只活在最末一条回复、且这一轮已经收尾时：新用户消息一进来（点击或手打）旧选项就自动失活；
    // 同时记下紧随每条回复的第一条用户消息，给已选中的选项加划线标记。
    let last_assistant = entries.iter().rposition(|e| matches!(e, Entry::Assistant { .. }));
    let after_last_user = entries.iter().rposition(|e| matches!(e, Entry::User { .. })).map_or(0, |u| u + 1);
    let mut next_user: Option<usize> = None;
    for i in (0..entries.len()).rev() {
        if matches!(entries[i], Entry::User { .. }) {
            next_user = Some(i);
        } else if matches!(entries[i], Entry::Assistant { .. }) {
            out[i].chosen_reply = next_user;
        }
        out[i].choices_live = !tail_running && Some(i) == last_assistant && i >= after_last_user;
    }
    out
}

/// 折行结果 → RenderLine，除首行外都标成延续行（鼠标复制时接上不换行）。
fn wrapped_lines(lines: Vec<Line<'static>>) -> Vec<RenderLine> {
    lines.into_iter().enumerate().map(|(i, line)| {
        let mut row = RenderLine::from(line);
        row.wrapped = i > 0;
        row
    }).collect()
}

/// 贴图占位的写法：与 `app::paste_from_clipboard` 写进输入框的同一个形（`[图片 <文件名>]`）。
const IMAGE_TAG_PREFIX: &str = "[图片 ";

/// 贴图缓存目录：与 `clipboard::dir` 同一处（`paths.cache` 可改）。
fn clipboard_dir() -> Option<std::path::PathBuf> { super::clipboard::dir() }

/// 用户文本里的图片占位 → `(起, 止, 图片绝对路径)`；只收真在缓存目录里的图片文件（死路径不染链接、不可点）。
fn image_tags(text: &str, dir: Option<&std::path::Path>) -> Vec<(usize, usize, std::path::PathBuf)> {
    let mut out = Vec::new();
    let Some(dir) = dir else { return out };
    let mut from = 0;
    while let Some(rel) = text[from..].find(IMAGE_TAG_PREFIX) {
        let start = from + rel;
        let name_at = start + IMAGE_TAG_PREFIX.len();
        let Some(len) = text[name_at..].find(']') else { break };
        let end = name_at + len + 1;
        from = end;
        let name = &text[name_at..name_at + len];
        if name.is_empty() || name.contains(['/', '\\']) || name.chars().any(|ch| ch.is_control()) { continue; }
        let path = dir.join(name);
        if super::links::is_image_path(&path) && path.is_file() { out.push((start, end, path)); }
    }
    out
}

/// 用户气泡的片段：占位那一段染成链接（目标 = 图片绝对路径），其余仍是二档正文色。
fn user_bubble_spans(ui: &UiState, text: &str, p: &Palette, dir: Option<&std::path::Path>) -> Vec<LinkSpan> {
    let body = Style::default().fg(p.body);
    let link = Style::default().fg(p.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut spans = Vec::new();
    let mut at = 0;
    for (start, end, path) in image_tags(text, dir) {
        if start > at { spans.extend(markdown::inline(ui, &text[at..start], body)); }
        spans.push(LinkSpan::styled(text[start..end].to_string(), link).web(Some(std::sync::Arc::from(path.display().to_string()))));
        at = end;
    }
    if at < text.len() { spans.extend(markdown::inline(ui, &text[at..], body)); }
    spans
}

fn render_assistant_body(ui: &UiState, text: &str, width: usize, choices_live: bool, chosen: Option<&str>, selected: Option<usize>) -> Vec<RenderLine> {
    let body_w = width.min(96).saturating_sub(BODY_INDENT.len()).max(12);
    let prefix = Span::raw(BODY_INDENT);
    markdown::render(ui, text, body_w, choices_live, chosen, selected).into_iter().map(|line| line.indent_span(prefix.clone())).collect()
}

/// 按光标位置分段构造 Span（每行 O(1) 次堆分配，而非逐字符分配）。
fn composer_lines(ui: &UiState, cols: usize) -> (Vec<Line<'static>>, (u16, u16)) {
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        return (vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(if ui.running { "生成中" } else { "说点什么" }, Style::default().fg(ui.palette.dim)),
        ])], (prompt_w as u16, 0));
    }

    let (mut rows, mut cur, mut run, mut used, mut cursor_row, mut cursor_col) = (Vec::new(), Vec::new(), String::new(), 0usize, 0usize, 0usize);
    let flush = |cur: &mut Vec<Span<'static>>, run: &mut String| {
        if !run.is_empty() { cur.push(Span::raw(std::mem::take(run))); }
    };
    for (idx, ch) in ui.input.char_indices() {
        if ch == '\n' {
            flush(&mut cur, &mut run);
            if idx == ui.cursor { cursor_row = rows.len(); cursor_col = 0; cur.push(Span::styled(" ", cursor_style)); }
            rows.push(std::mem::take(&mut cur));
            used = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            flush(&mut cur, &mut run);
            rows.push(std::mem::take(&mut cur));
            used = 0;
        }
        if idx == ui.cursor {
            flush(&mut cur, &mut run);
            cursor_row = rows.len(); cursor_col = used;
            cur.push(Span::styled(ch.to_string(), cursor_style));
        } else {
            run.push(ch);
        }
        used += w;
    }
    flush(&mut cur, &mut run);
    if ui.cursor == ui.input.len() {
        if used + 1 > room && used > 0 { rows.push(std::mem::take(&mut cur)); used = 0; }
        cursor_row = rows.len(); cursor_col = used;
        cur.push(Span::styled(" ", cursor_style));
    }
    rows.push(cur);

    let total = rows.len();
    let show = INPUT_MAX_ROWS.min(total);
    let start = if total <= show { 0 } else { cursor_row.saturating_sub(show - 1).min(total - show) };
    let lines: Vec<Line<'static>> = rows.into_iter().enumerate().skip(start).take(show).map(|(i, row)| {
        let mut spans = Vec::with_capacity(row.len() + 1);
        if i == 0 {
            spans.push(Span::styled(PROMPT, Style::default().fg(ui.palette.accent)));
        } else if i == start && start > 0 {
            spans.push(Span::styled(format!("↑{}", " ".repeat(prompt_w.saturating_sub(1))), Style::default().fg(ui.palette.dim)));
        } else {
            spans.push(Span::raw(" ".repeat(prompt_w)));
        }
        spans.extend(row);
        Line::from(spans)
    }).collect();
    (lines, ((prompt_w + cursor_col) as u16, (cursor_row - start) as u16))
}

fn draw_composer(frame: &mut Frame, area: Rect, rows: &[Line<'static>]) {
    let skip = rows.len().saturating_sub(area.height as usize);
    frame.render_widget(Paragraph::new(rows.iter().skip(skip).cloned().collect::<Vec<_>>()), area);
}

fn footer_version() -> String { format!("v{}", crate::version_tag()) }

/// 本地 `.md` 目标必须能解析到真实文件才算链接（死路径既不可点、点了也不提示）；
/// 解析顺序与 `open_link` 一致：先来源文档目录，再 cwd。
fn md_exists(raw: &str, base_dir: Option<&std::path::Path>, cwd: &std::path::Path) -> bool {
    base_dir.is_some_and(|d| markdown::resolve_md_target(raw, d).is_some())
        || markdown::resolve_md_target(raw, cwd).is_some()
}

pub(super) fn line_hits(line: &RenderLine, palette: &Palette, area: Rect, row: usize, base_dir: Option<&std::path::Path>, cwd: &std::path::Path, hits: &mut Vec<LinkHit>) {
    let shift = match line.line.alignment {
        Some(ratatui::layout::Alignment::Right) => area.width.saturating_sub(line.line.width() as u16),
        Some(ratatui::layout::Alignment::Center) => area.width.saturating_sub(line.line.width() as u16) / 2,
        _ => 0,
    };
    let bounds = |start: u16, end: u16| {
        let col = shift.saturating_add(start);
        let end = shift.saturating_add(end).min(area.width);
        (col < end).then_some((area.x + col, area.x + end))
    };
    let row = area.y + row as u16;
    for (start, end, url) in &line.web {
        // 本地 .md 目标在渲染时就核过存在性（死路径不带目标），这里不再查盘。
        let web = super::links::web_url(url).is_some();
        if let Some((col, end)) = bounds(*start, *end) {
            // 网页链接的 base_dir 置空；本地 .md 目标沿用调用方给的来源目录。
            let base = (!web).then(|| base_dir.map(std::path::Path::to_path_buf)).flatten();
            hits.push(LinkHit { row, col, end, path: url.clone(), base_dir: base });
        }
    }
    for (start, end, path) in scan_md_links(&line.line, palette) {
        if !md_exists(&path, base_dir, cwd) { continue; }
        if !line.web.iter().any(|(a, b, _)| start < *b && end > *a) {
            if let Some((col, end)) = bounds(start, end) {
                hits.push(LinkHit { row, col, end, path: path.into(), base_dir: base_dir.map(std::path::Path::to_path_buf) });
            }
        }
    }
}


pub(super) fn is_link_style(style: &Style, palette: &Palette) -> bool {
    style.add_modifier.contains(Modifier::UNDERLINED) && style.fg == Some(palette.mention)
}

/// 扫已渲染的可见行，返回 `(起始列, 结束列, 目标)`；链接样式整段优先（可含空格），其余按标准 `.md` 路径 token 扫。
pub(super) fn scan_md_links(line: &Line<'_>, palette: &Palette) -> Vec<(u16, u16, String)> {
    let mut out = Vec::new();
    let mut col = 0u16;
    for span in &line.spans {
        let w = span.content.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0).max(1) as u16).sum::<u16>();
        let linked = is_link_style(&span.style, palette);
        if let Some(t) = linked.then(|| markdown::md_target(&span.content)).flatten() {
            out.push((col, col + w, t));
        } else {
            out.extend(scan_plain(&span.content).into_iter().map(|(a, b, t)| (col + a, col + b, t)));
        }
        col += w;
    }
    out
}

fn scan_plain(text: &str) -> Vec<(u16, u16, String)> {
    let (mut cols, mut col) = (Vec::with_capacity(text.len() + 1), 0u16);
    for (i, ch) in text.char_indices() {
        cols.push((i, col));
        col += UnicodeWidthChar::width(ch).unwrap_or(0).max(1) as u16;
    }
    cols.push((text.len(), col));
    let at = |byte: usize| cols.iter().rev().find(|(b, _)| *b <= byte).map_or(col, |(_, c)| *c);

    let (mut out, mut start, mut buf) = (Vec::new(), 0usize, String::new());
    for (i, ch) in text.char_indices() {
        if !(ch.is_whitespace() || markdown::MD_TOKEN_SEP.contains(ch)) {
            if buf.is_empty() { start = i; }
            buf.push(ch);
            continue;
        }
        if let Some(t) = markdown::md_target(&buf) { out.push((at(start), at(i), t)); }
        buf.clear();
    }
    if let Some(t) = markdown::md_target(&buf) { out.push((at(start), at(text.len()), t)); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_panel_says_each_thing_once_and_hides_the_internal_path() {
        use ratatui::{backend::TestBackend, Terminal};
        let md = std::env::temp_dir().join(format!("rumi-notice-panel-{}/latest.md", std::process::id()));
        std::fs::create_dir_all(md.parent().unwrap()).unwrap();
        std::fs::write(&md, "# 摘要\n").unwrap();
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), "/tmp".into());
        ui.notices = vec![crate::notify::Notice {
            from: "dws".into(), text: "许倩：就 1.4".into(), md: Some(md.display().to_string()),
        }];
        ui.panel.switch(super::super::detail::Target::Notices);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let screen: String = (0..12).map(|y| row_of(terminal.backend().buffer(), y, 80)).collect();
        let flat = screen.replace(' ', ""); // 宽字符后的占位格也是空格，比对时去掉
        assert_eq!(flat.matches("通知").count(), 1, "标题只出现一次：{screen}");
        assert!(flat.contains("通知1"), "条数挂在顶栏徽章上（通知 1）：{screen}");
        assert!(!flat.contains("共1条"), "不再另起一行「共 N 条」：{screen}");
        assert!(!flat.contains("行尾") && !flat.contains("当前"), "不再有两遍计数/操作提示：{screen}");
        assert!(flat.contains("dws") && flat.contains("许倩") && flat.contains("就1.4"), "来源成组头、要点与说明分行：{screen}");
        assert!(!screen.contains("latest.md"), "内部路径不进屏幕：{screen}");
        assert!(flat.contains("详情→"), "详情单起一行、可点：{screen}");
        assert!(ui.link_hits.iter().any(|h| h.path.ends_with("latest.md")), "「详情」要点得开：{:?}", ui.link_hits.iter().map(|h| h.path.to_string()).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(md.parent().unwrap());
    }

    #[test]
    fn notice_badge_names_senders_and_stays_clickable() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), "/tmp".into());
        let notice = |from: &str| crate::notify::Notice { from: from.into(), text: "待顶".into(), md: None };
        let mut terminal = Terminal::new(TestBackend::new(60, 3)).unwrap();
        // 清单空就不画（没有常驻的淡色入口）。
        terminal.draw(|frame| draw_footer_hint(frame, Rect::new(0, 2, 60, 1), &mut ui)).unwrap();
        assert!(ui.notice_hit.is_none(), "一条通知都没有就不画徽标");
        ui.notices = vec![notice("goal")];
        terminal.draw(|frame| draw_footer_hint(frame, Rect::new(0, 2, 60, 1), &mut ui)).unwrap();
        let (y, lo, hi) = ui.notice_hit.expect("有挂着的事时徽标要可点");
        assert_eq!(y, 2);
        assert_eq!(hi - lo, 6, "「goal 1」占 6 列（尾空格不算命中区）");
        // 宽字符后面那格是占位空格，比对时去掉空格。
        let row: String = (lo..hi).map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string()).collect();
        assert_eq!(row.replace(' ', ""), "goal1");
        let accent = ui.palette.accent;
        assert_eq!(terminal.backend().buffer()[(lo, y)].fg, accent, "徽标用主题色，不是链接蓝");
        // 来源是现算的：新挂一个执行器写通知就多一档，不写死 dws/goal。
        ui.notices = vec![notice("goal"), notice("dws"), notice("bench")];
        terminal.draw(|frame| draw_footer_hint(frame, Rect::new(0, 2, 60, 1), &mut ui)).unwrap();
        let (_, lo, hi) = ui.notice_hit.expect("徽标可点");
        let row: String = (lo..hi).map(|x| terminal.backend().buffer()[(x, 2)].symbol().to_string()).collect();
        assert_eq!(row.replace(' ', ""), "bench1·dws1·goal1");
    }

    #[test]
    fn footer_band_items_are_separated_by_two_columns() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "/tmp".into());
        ui.notices.push(crate::notify::Notice { from: "goal".into(), text: "待顶".into(), md: None });
        ui.jobs_running = 2;
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 93_200; }
        ui.token_anim = Some(TokenAnim { from: 93_200, to: 93_200, started: Instant::now() });
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        let row = row_of(terminal.backend().buffer(), 0, 60);
        // 宽字符占位格是空格，按步宽逐格拼才能还原文案（同 hints 测试的做法）。
        let buffer = terminal.backend().buffer();
        let mut band = String::new();
        let mut x = row.find("93.2K").expect("底栏要写上下文 token") as u16;
        while x < 60 {
            let s = buffer[(x, 0)].symbol();
            band.push_str(s);
            x += UnicodeWidthStr::width(s).max(1) as u16;
        }
        let mut full = String::new();
        let mut x0 = 0u16;
        while x0 < 60 {
            let s = buffer[(x0, 0)].symbol();
            full.push_str(s);
            x0 += UnicodeWidthStr::width(s).max(1) as u16;
        }
        assert!(full.trim_start().starts_with("/tmp  93.2K  后台 2  goal 1"), "左侧依次贴左、隔 {FOOTER_GAP} 列：{full:?}");
        assert!(band.starts_with("93.2K  后台 2  goal 1"), "状态项隔 {FOOTER_GAP} 列：{band:?}");
        assert!(row.ends_with(' ') && row.trim_end().ends_with(footer_version().as_str()), "右端只放版本号并留 1 格边距：{row:?}");
        let between = row.split("goal 1").nth(1).unwrap_or_default().split(footer_version().as_str()).next().unwrap_or_default();
        assert!(between.trim().is_empty() && between.len() > FOOTER_GAP as usize, "版本号单独靠右，与左侧内容拉开距离：{row:?}");
    }

    #[test]
    fn version_number_is_clickable_as_a_whole_when_an_update_is_available() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "/tmp".into());
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert!(ui.update_hit.is_none(), "没更新时版本号不抢点击");
        // 后台查到主线有新提交：整段版本号带 ↑、染主题色 + 粗体，整段可点。
        ui.update_available = true;
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        let (y, lo, hi) = ui.update_hit.expect("有更新时版本号要可点");
        let buffer = terminal.backend().buffer();
        let text: String = (lo..hi).map(|x| buffer[(x, y)].symbol().to_string()).collect();
        assert_eq!(text, format!("↑ {}", footer_version()), "命中区＝整个版本号（含 ↑ 记号）");
        assert_eq!(hi, 59, "右端仍留 1 格边距");
        assert_eq!(buffer[(lo, y)].fg, ui.palette.accent, "有更新时用主题色");
        assert_eq!(buffer[(lo, y)].modifier, Modifier::BOLD);
    }

    #[test]
    fn compacting_brightens_at_once_and_lands_on_the_new_size_in_one_frame() {
        use ratatui::{backend::TestBackend, Terminal};
use crate::tui::app::TOKEN_HOLD_MS;
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "/tmp".into());
        let (accent, dim) = (ui.palette.accent, ui.palette.dim);
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 93_200; }
        ui.token_anim = Some(TokenAnim { from: 93_200, to: 93_200, started: Instant::now() });
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        let token_cell = |t: &Terminal<TestBackend>| {
            let b = t.backend().buffer();
            let x = (0..60u16).find(|&x| b[(x, 0)].symbol().starts_with(|c: char| c.is_ascii_digit())).expect("底栏要写上下文 token");
            (b[(x, 0)].fg, b[(x, 0)].modifier)
        };
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (dim, Modifier::BOLD), "压缩前是 dim");
        // 发起压缩：当帧就亮，数字开始往下降（保留段 + 固定开销的预期值）。
        ui.compact_running = true;
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 12_000; }
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (accent, Modifier::BOLD), "/compact 发起就亮");
        // 压完：一瞬间到位（不缓动），保持期内仍是主题色。
        ui.compact_running = false;
        let now = Instant::now();
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 15_400; }
        ui.token_anim = Some(TokenAnim { from: 15_400, to: 15_400, started: now });
        ui.token_glow_until = Some(now + Duration::from_millis(TOKEN_HOLD_MS));
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (accent, Modifier::BOLD), "落位后还亮着停一拍");
        assert!(row_of(terminal.backend().buffer(), 0, 60).contains("15.4K"), "一帧就到压缩后的大小，不再缓动");
        // 保持期到点：落回 dim。
        std::thread::sleep(Duration::from_millis(TOKEN_HOLD_MS + 50));
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (dim, Modifier::BOLD), "保持期过后落回 dim");
    }

    #[test]
    fn tokens_are_always_bold_and_brighten_while_working_then_settle_back_to_dim() {
        use ratatui::{backend::TestBackend, Terminal};
        use crate::tui::app::TOKEN_HOLD_MS;
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "/tmp".into());
        let (accent, dim) = (ui.palette.accent, ui.palette.dim);
        // 静止（含重启带回来的同一个值）：dim + 粗体。
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 93_200; }
        ui.token_anim = Some(TokenAnim { from: 93_200, to: 93_200, started: Instant::now() });
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        let token_cell = |t: &Terminal<TestBackend>| {
            let b = t.backend().buffer();
            let x = (0..60u16).find(|&x| b[(x, 0)].symbol().starts_with(|c: char| c.is_ascii_digit())).expect("底栏要写上下文 token");
            (b[(x, 0)].fg, b[(x, 0)].modifier)
        };
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (dim, Modifier::BOLD), "静止时 dim，但一直粗体");
        // 回车开新一轮：新 token 还没回来，这一帧就亮（整轮保持主题色）。
        ui.running = true;
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (accent, Modifier::BOLD), "回车当帧就变色，不等新 token");
        ui.running = false;
        // 新值到达：缓动期间（数字在走）仍是主题色，粗体不变。
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 120_000; }
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (accent, Modifier::BOLD), "数字在走时用主题色");
        // 缓动到点：数字停了，但还保持一拍主题色，不立即落回。
        std::thread::sleep(Duration::from_millis(TOKEN_ANIM_MS + 100));
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (accent, Modifier::BOLD), "停下后再保持 {TOKEN_HOLD_MS}ms 主题色");
        assert!(row_of(terminal.backend().buffer(), 0, 60).contains("120.0K"), "数字已停下，只剩保持期");
        // 保持期到点：落回 dim。
        std::thread::sleep(Duration::from_millis(TOKEN_HOLD_MS));
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        assert_eq!(token_cell(&terminal), (dim, Modifier::BOLD), "保持期过了才落回 dim");
        assert!(!ui.token_anim_running(), "到点后不再要求重绘");
    }

    #[test]
    fn streaming_status_is_separated_and_distinguishes_thinking_and_tools() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.running = true;
        ui.streaming = "正在输出的正文".into();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..12).map(|y| {
            let mut row = String::new();
            let mut x = 0;
            while x < 58 {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                x += UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            row
        }).collect();
        let body = rows.iter().position(|row| row.contains("正在输出的正文")).unwrap();
        let status = rows.iter().position(|row| row.contains("正在回复…")).unwrap();
        assert_eq!(status, body + 2, "{rows:?}");
        assert!(rows[body + 1].trim().is_empty());
        assert_eq!(status_text(None, false, None, ""), "正在琢磨");
        assert_eq!(status_text(None, false, Some(Duration::from_secs(2)), ""), "正在琢磨");
        assert_eq!(status_text(None, false, Some(Duration::from_secs(4)), ""), "正在琢磨");
        assert_eq!(status_text(None, false, Some(Duration::from_secs(6)), ""), "正在琢磨  6s");
        assert_eq!(status_text(None, false, Some(Duration::from_secs(3)), "核对流式事件字段"), "核对流式事件字段");
        assert_eq!(status_text(None, false, Some(Duration::from_secs(6)), "核对流式事件字段"), "核对流式事件字段  6s");
        assert_eq!(status_text(Some(("read", "")), false, None, ""), "正在 read");
        assert_eq!(status_text(Some(("read", "src/main.rs")), false, None, ""), "正在 read：src/main.rs");
        assert_eq!(status_text(Some(("web_search", "rust")), false, None, ""), "正在联网搜索：rust");
        assert_eq!(status_text(Some(("read", "")), true, None, ""), "正在 read");
        assert_eq!(status_text(Some(("shell", "")), false, Some(Duration::from_secs(9)), ""), "正在执行 shell  9s");
        assert_eq!(status_text(Some(("shell", "cd /tmp && python3 -B executors/manas/checks.py")), false, Some(Duration::from_secs(4)), ""), "正在执行 checks.py");
        assert_eq!(status_text(Some(("shell", "cd /tmp && python3 -B executors/manas/checks.py")), false, Some(Duration::from_secs(6)), ""), "正在执行 checks.py  6s");
        assert_eq!(status_text(Some(("shell", "/usr/bin/git status")), false, None, ""), "正在执行 git status");
        assert_eq!(shell_summary("cd ~/repo && env -u NO_COLOR timeout 300 cargo test --all-targets 2>&1 | tail -5"), "cargo test");
        assert_eq!(shell_summary("sh scripts/gate.sh"), "gate.sh");
        assert_eq!(status_text(Some(("aide__await_sessions", "")), false, Some(Duration::from_secs(18)), ""), "正在 aide__await_sessions  18s");
    }

    #[test]
    fn web_hits_follow_wrapped_labels_and_stay_inside_viewport() {
        let palette = crate::theme::load();
        let ui = UiState::new(palette, "tester".into(), ".".into());
        let url = "https://aide.example.test/?tenantCode=abc&sessionId=SES_42#detail";
        let lines = render_assistant_body(&ui, &format!("[自助餐用例整桌取消失败链接]({url})"), 14, true, None, None);
        assert!(lines.len() > 1);
        for (i, line) in lines.iter().enumerate() {
            let mut hits = Vec::new();
            line_hits(line, &palette, Rect::new(5, 3, 10, 4), i, None, std::path::Path::new("."), &mut hits);
            let hit = hits.first().expect("each visible wrapped fragment links to the same URL");
            assert_eq!(hit.path.as_ref(), url);
            assert_eq!(hit.row, 3 + i as u16);
            assert!(hit.col >= 7 && hit.end <= 15);
        }
    }

    fn tmp_md(tag: &str) -> String {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::temp_dir().join(format!("rumi-view-{tag}-{n}.md"));
        std::fs::write(&p, "x").unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn wrapped_bare_md_paths_stay_clickable() {
        let palette = crate::theme::load();
        let ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let target = tmp_md("bare").as_str().to_string();
        let lines = render_assistant_body(&ui, &format!("见 {target} 尾部"), 40, true, None, None);
        assert!(lines.len() > 1, "用例需要折行");
        let mut seen = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let mut hits = Vec::new();
            line_hits(l, &palette, Rect::new(0, 0, 40, 10), i, None, std::path::Path::new("."), &mut hits);
            seen.extend(hits.iter().map(|h| h.path.to_string()));
        }
        assert!(!seen.is_empty(), "裸写的 .md 路径折行后没有命中");
        assert!(seen.iter().all(|p| p == &target), "每段都要指回完整路径：{seen:?}");
    }

    #[test]
    fn wrapped_md_links_stay_clickable_on_every_fragment() {
        let palette = crate::theme::load();
        let ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let target = tmp_md("link").as_str().to_string();
        let lines = render_assistant_body(&ui, &format!("细节在 [名字]({target}) 尾部"), 40, true, None, None);
        assert!(lines.len() > 1, "用例需要折行");
        let mut seen = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let mut hits = Vec::new();
            line_hits(l, &palette, Rect::new(0, 0, 40, 10), i, Some(std::path::Path::new("/tmp")), std::path::Path::new("."), &mut hits);
            seen.extend(hits.iter().map(|h| (h.path.to_string(), h.base_dir.is_some())));
        }
        assert!(!seen.is_empty(), "折行后整条链接丢了命中");
        assert!(seen.iter().all(|(p, base)| p == &target && *base), "每段都要指回完整目标并带上来源目录：{seen:?}");
    }

    #[test]
    fn wrapped_md_link_in_table_cell_is_clickable() {
        let palette = crate::theme::load();
        let ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let target = tmp_md("cell").as_str().to_string();
        let md = format!("| 文件 | 改了什么 |\n|---|---|\n| [本机现场]({target}) | 目标跟文本一起走，折行后每段都能点 |");
        let lines = render_assistant_body(&ui, &md, 60, true, None, None);
        let mut seen = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let mut hits = Vec::new();
            line_hits(l, &palette, Rect::new(0, 0, 60, 20), i, None, std::path::Path::new("."), &mut hits);
            seen.extend(hits.iter().map(|h| h.path.to_string()));
        }
        assert!(!seen.is_empty(), "表格单元格里的 md 链接没有命中");
        assert!(seen.iter().all(|p| p == &target), "表格里的折行链接要指回完整目标：{seen:?}");
    }

    #[test]
    fn dead_md_paths_are_not_clickable() {
        let palette = crate::theme::load();
        let ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let md = "见 archive/nope-does-not-exist.md 与 [名字](archive/nope.md) 以及 ./还缺.md";
        let lines = render_assistant_body(&ui, md, 60, true, None, None);
        let mut hits = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            line_hits(l, &palette, Rect::new(0, 0, 60, 20), i, None, std::path::Path::new("."), &mut hits);
        }
        assert!(hits.is_empty(), "死路径不该留下可点命中（命中数 {}）", hits.len());
    }

    #[test]
    fn scans_paths_and_link_spans() {
        let palette = crate::theme::load();
        let line = Line::from(vec![Span::raw("见 "), Span::raw("docs/ARCHITECTURE.md"), Span::raw(" 与 ./archive/a.md 和 https://x/y.md")]);
        let hits = scan_md_links(&line, &palette);
        assert_eq!(hits.iter().map(|h| h.2.as_str()).collect::<Vec<_>>(), vec!["docs/ARCHITECTURE.md", "./archive/a.md"]);
        assert_eq!((hits[0].0, hits[0].1), (3, 23));
        let link = Line::from(Span::styled("docs/My Doc.md", Style::default().fg(palette.mention).add_modifier(Modifier::UNDERLINED)));
        assert_eq!(scan_md_links(&link, &palette).first().map(|h| (h.0, h.2.clone())), Some((0, "docs/My Doc.md".to_string())));
    }

    #[test]
    fn panel_top_bar_buttons_are_clickable_and_navigate() {
        use ratatui::{backend::TestBackend, Terminal};
        use crossterm::event::{MouseButton, MouseEventKind};
        use super::super::detail::{PanelBtn, Target};
        let dir = std::env::temp_dir().join(format!("rumi-panel-nav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.md"), dir.join("b.md"));
        std::fs::write(&a, "# A\n\n正文 A\n").unwrap();
        std::fs::write(&b, "# B\n\n正文 B\n").unwrap();
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.panel.switch(Target::Doc(a.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        let click = |ui: &mut UiState, col: u16, row: u16, tx: &tokio::sync::mpsc::UnboundedSender<crate::turn::AgentMsg>| {
            super::super::handle_mouse(MouseEventKind::Down(MouseButton::Left), col, row, ui, tx);
        };
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert_eq!(ui.panel_hits.len(), 1, "刚打开只有 × 可点：{:?}", ui.panel_hits);
        let (y, lo, hi, btn) = ui.panel_hits[0];
        assert_eq!(btn, PanelBtn::Close);
        click(&mut ui, lo, y, &tx);
        assert!(!ui.panel.is_open(), "点 × 要能关面板");
        assert!(hi == lo + 1, "按钮占 1 列：{lo}..{hi}");
        // 点进第二篇后：‹ × 可点（前进栈空，› 不点亮）；点 ‹ 退回后 › 才有。
        ui.panel.switch(Target::Doc(a.clone()));
        ui.panel.switch(Target::Doc(b.clone()));
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let btns = |ui: &UiState| ui.panel_hits.iter().map(|h| h.3).collect::<Vec<_>>();
        assert_eq!(btns(&ui), vec![PanelBtn::Back, PanelBtn::Close], "点过链接才有后退，看不到「前进」");
        let at = |ui: &UiState, want: PanelBtn| ui.panel_hits.iter().find(|h| h.3 == want).map(|h| (h.0, h.1)).expect("按钮命中区");
        let (y, x) = at(&ui, PanelBtn::Back);
        click(&mut ui, x, y, &tx);
        assert_eq!(ui.panel.target, Target::Doc(a.clone()), "点 ‹ 退回上一篇");
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert_eq!(btns(&ui), vec![PanelBtn::Forward, PanelBtn::Close], "退回后能前进");
        let (y, x) = at(&ui, PanelBtn::Forward);
        click(&mut ui, x, y, &tx);
        assert_eq!(ui.panel.target, Target::Doc(b), "点 › 前进");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_panel_dims_the_body_but_keeps_links_white_and_underlined() {
        use ratatui::{backend::TestBackend, Terminal};
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let mut ui = UiState::new(p, "t".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "q".into() },
            Entry::Assistant { text: "见 [MD](docs/ARCHITECTURE.md) 与 正文".into() },
        ];
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, true)).unwrap();
        let buffer = terminal.backend().buffer();
        let cells: Vec<_> = (0..24u16).flat_map(|y| (0..60u16).map(move |x| (x, y))).map(|(x, y)| buffer[(x, y)].clone()).collect();
        let plain = cells.iter().find(|c| c.bg == p.code_bg).expect("历史行应画成深灰骨架条");
        assert_eq!(plain.fg, p.code_bg, "骨架屏：统一用比 dim 更弱化的 code_bg");
        assert_eq!(plain.bg, p.code_bg, "骨架屏：fg == bg == code_bg");
        assert!(!plain.modifier.contains(Modifier::UNDERLINED));
        assert!(cells.iter().all(|c| c.symbol() != "见"), "骨架屏不透出原文字符");
        // 面板开着期间新来的对话不受影响：正常显示清晰文字（fg != bg）。
        ui.entries.push(Entry::Assistant { text: "新回复内容".into() });
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, true)).unwrap();
        let buffer2 = terminal.backend().buffer();
        let cells2: Vec<_> = (0..24u16).flat_map(|y| (0..60u16).map(move |x| (x, y))).map(|(x, y)| buffer2[(x, y)].clone()).collect();
        let new_ch = cells2.iter().find(|c| c.symbol() == "新").expect("新回复要画出来");
        assert_eq!(new_ch.fg, p.body, "新对话不受骨架屏影响：前景正常");
        assert_ne!(new_ch.bg, p.body, "新对话不受骨架屏影响：不填同色块背景");
    }

    #[test]
    fn caret_follows_input_cursor() {
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/".into());
        ui.input = "ab\n中c".into(); ui.cursor = 6; assert_eq!(composer_lines(&ui, 40).1, (4, 1));
        ui.input = "abcd".into(); ui.cursor = 4; assert_eq!(composer_lines(&ui, 4).1, (2, 2));
    }

    fn screen_rows(ui: &mut UiState, w: u16, h: u16) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..h).map(|y| {
            let mut row = String::new();
            let mut x = 0;
            while x < w - 2 {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                x += UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            row.trim_end().to_string()
        }).collect()
    }

    #[test]
    fn multi_segment_reply_keeps_one_name_and_drops_the_bar() {
        let t = |n: &str| Entry::Tool { call_id: None, name: n.into(), hint: String::new(), done: true, is_err: false };
        // 与真实历史一致的一回合：工具 → 正文 → 工具 → 正文（工具不落行，但分组仍按整回合算）。
        let entries = vec![
            Entry::User { text: "aide list".into() },
            t("mcp"),
            Entry::Assistant { text: "已加载 aide 服务。".into() },
            t("aide__list_sessions"),
            Entry::Assistant { text: "共有 82 个会话。".into() },
        ];
        let groups = reply_groups(&entries, false);
        assert!(groups[1].grouped && groups[2].grouped && groups[2].named && groups[3].grouped && groups[4].grouped && !groups[4].named, "{groups:?}");
        assert!(!groups[0].grouped);

        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = entries;
        ui.scroll_from_bottom = 0;
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        let name = crate::agent_name();
        assert_eq!(rows.iter().filter(|r| r.contains(name.as_str())).count(), 1, "只首段带名字");
        assert!(!joined.contains("20:42"), "不再显示消息时间（时间戳随 0.19.8 去掉）：{joined}");
        let first_body = rows.iter().position(|r| r.contains("已加载 aide 服务")).unwrap();
        let second_body = rows.iter().position(|r| r.contains("共有 82 个会话")).unwrap();
        for row in [first_body, second_body] {
            assert!(rows[row].starts_with(BODY_INDENT), "{row}: {joined}");
        }
        assert!(!joined.contains("mcp") && !joined.contains("aide__list_sessions"), "工具动作不落行：{joined}");
        assert!(!joined.contains('│'), "不再有连接线：{joined}");
        assert!(rows[rows.iter().position(|r| r.contains(name.as_str())).unwrap()].starts_with(name.as_str()), "{joined}");
        // 单段回复保持原样：有名字、无连接线。
        let single = vec![Entry::User { text: "q".into() }, Entry::Assistant { text: "只有一段。".into() }];
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = single;
        let joined = screen_rows(&mut ui, 60, 12).join("\n");
        assert!(joined.contains(name.as_str()) && !joined.contains('│') && !joined.contains("10:00:00"), "{joined}");
    }

    #[test]
    fn single_segment_reply_leaves_four_blank_rows() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "问一".into() },
            Entry::Assistant { text: "答一".into() },
            Entry::User { text: "问二".into() },
        ];
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        let i_ans = rows.iter().position(|r| r.contains("答一")).unwrap_or_else(|| panic!("缺答复行：{joined}"));
        let i_next = rows.iter().position(|r| r.contains("问二")).unwrap_or_else(|| panic!("缺下一句：{joined}"));
        assert_eq!(i_next - i_ans - 1, REPLY_TAIL_BLANKS, "单段回复下方留 {REPLY_TAIL_BLANKS} 行空白：{joined}");
        for row in &rows[i_ans + 1..i_next] {
            assert!(row.is_empty(), "回复下方这几行必须是空白：{row:?}");
        }
    }

    #[test]
    fn transcript_top_blank_is_content_not_viewport() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        // 空会话：内容最前面那行空行 → 欢迎行落在第 2 行。
        let rows = screen_rows(&mut ui, 60, 12);
        assert!(rows[0].is_empty(), "欢迎态顶部要空一行：{rows:?}");
        assert!(rows[1].contains(crate::agent_name().as_str()), "欢迎行贴第 2 行：{rows:?}");

        // `/clear` 之后只剩一条提示（Hint）：同样不贴顶。
        ui.entries = vec![Entry::Hint { text: "已清空对话，上一轮已存档".into() }];
        ui.transcript_cache.clear();
        let rows = screen_rows(&mut ui, 60, 12);
        assert!(rows[0].is_empty(), "清空后顶部仍留一行：{rows:?}");
        assert!(rows[1].contains("已清空对话"), "提示落在第 2 行：{rows:?}");

        // 长对话滚到中段：那行空白已随内容滚走，顶行就是正文（不留固定边界、不挤掉可用高度）。
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = (0..40).flat_map(|i| [Entry::User { text: format!("问{i}") }, Entry::Assistant { text: format!("答{i}") }]).collect();
        ui.scroll_from_bottom = 30;
        let rows = screen_rows(&mut ui, 60, 12);
        assert!(!rows[0].is_empty(), "滚动后顶行应是正文、不是留白：{rows:?}");
        // 贴底看最新内容时，顶行也是正文（不再是 0.24.1 那条不动的留白）。
        ui.scroll_from_bottom = 0;
        let rows = screen_rows(&mut ui, 60, 12);
        assert!(!rows[0].is_empty(), "贴底时顶部也不该固定空一行：{rows:?}");

        // 滚到最顶端：开头那行空白还在，正文仍不贴顶。
        ui.scroll_from_bottom = usize::MAX;
        let rows = screen_rows(&mut ui, 60, 12);
        assert!(rows[0].is_empty(), "滚到最顶端时开头那行空白回来：{rows:?}");
        assert!(rows[1].contains("问0"), "紧接着是第一条内容：{rows:?}");
    }

    #[test]
    fn folded_reply_keeps_one_blank_row() {
        let t = |n: &str| Entry::Tool { call_id: None, name: n.into(), hint: String::new(), done: true, is_err: false };
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "问一".into() },
            Entry::Assistant { text: "段一".into() },
            t("shell"),
            Entry::Assistant { text: "段二".into() },
            Entry::User { text: "问二".into() },
        ];
        let rows = screen_rows(&mut ui, 60, 18);
        let joined = rows.join("\n");
        let at = |s: &str| rows.iter().position(|r| r.contains(s)).unwrap_or_else(|| panic!("缺「{s}」：{joined}"));
        let (i_first, i_second, i_next) = (at("段一"), at("段二"), at("问二"));
        assert_eq!(i_second - i_first - 1, 1, "折叠回合的段间只空 1 行：{joined}");
        assert_eq!(i_next - i_second - 1, 1, "折叠回合结束后仍只空 1 行：{joined}");
    }

    #[test]
    fn steer_round_keeps_a_single_name() {
        // 运行中插话（追问）：插话那行不新起一轮——整轮只首次带发言名，后续正文直接接上。
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "问一".into() },
            Entry::Assistant { text: "答一。".into() },
            Entry::User { text: "插话一句".into() },
            Entry::Hint { text: crate::tui::app::STEER_HINT.into() },
            Entry::Assistant { text: "答插话。".into() },
        ];
        let rows = screen_rows(&mut ui, 60, 20);
        let joined = rows.join("\n");
        assert_eq!(rows.iter().filter(|r| r.contains(crate::agent_name().as_str())).count(), 1, "追问那一轮内只一个人名：{joined}");
        assert!(joined.contains("插话一句") && joined.contains("答插话"), "插话与后续答复都要看得见：{joined}");
    }

    #[test]
    fn running_turn_streams_the_next_segment_as_a_continuation() {
        let entries = vec![
            Entry::User { text: "q".into() },
            Entry::Assistant { text: "第一段。".into() },
            Entry::Tool { call_id: None, name: "shell".into(), hint: String::new(), done: true, is_err: false },
        ];
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = entries;
        ui.running = true;
        ui.streaming = "第二段正在输出".into();
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        assert_eq!(rows.iter().filter(|r| r.contains(crate::agent_name().as_str())).count(), 1, "{joined}");
        let streamed = rows.iter().position(|r| r.contains("第二段正在输出")).unwrap();
        assert!(rows[streamed].starts_with(BODY_INDENT), "{joined}");
    }

    #[test]
    fn tool_actions_never_leave_a_row_and_running_line_aligns_with_body() {
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let mut ui = UiState::new(p, "t".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "q".into() },
            Entry::Assistant { text: "先看一下。".into() },
            Entry::Tool { call_id: None, name: "shell".into(), hint: "git status".into(), done: true, is_err: true },
            Entry::Tool { call_id: None, name: "edit".into(), hint: "view.rs".into(), done: false, is_err: false },
            Entry::Assistant { text: "看完了。".into() },
        ];
        ui.running = true;
        ui.active_tool = Some("edit".into());
        ui.active_since = Some(std::time::Instant::now());
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        assert!(!joined.contains("shell") && !joined.contains("git status"), "已完成（哪怕失败）的工具也不落行：{joined}");
        assert!(!joined.contains('▏') && !joined.contains('✗'), "不再有工具行前缀：{joined}");
        let row = rows.iter().find(|r| r.contains("正在 edit")).unwrap_or_else(|| panic!("缺正在状态行：{joined}"));
        assert!(row.starts_with(BODY_INDENT), "与正文首字对齐：{row:?}");
        assert!(row.starts_with(&format!("{BODY_INDENT}正在")), "没有前缀记号：{row:?}");
        assert!(row.contains("正在 edit：view.rs"), "运行中带参数：{row:?}");
        // 两个正文段仍属同一组：只有第一段带发言名，段间留空行。
        assert_eq!(rows.iter().filter(|r| r.contains(crate::agent_name().as_str())).count(), 1, "只首段带名字：{joined}");
        let i_first = rows.iter().position(|r| r.contains("先看一下")).unwrap();
        let i_second = rows.iter().position(|r| r.contains("看完了")).unwrap();
        assert!(i_second > i_first + 1 && rows[i_first + 1].is_empty(), "段间仍留空行：{joined}");
    }

    #[test]
    fn user_question_sits_in_the_body_tier_like_the_answer() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        let body = ui.palette.body;
        ui.entries = vec![
            Entry::User { text: "问句甲乙".into() },
            Entry::Assistant { text: "答句丙丁".into() },
        ];
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let fg_of = |ch: &str| (0..10u16).flat_map(|y| (0..60u16).map(move |x| (x, y)))
            .find(|&(x, y)| buffer[(x, y)].symbol() == ch).map(|(x, y)| buffer[(x, y)].fg);
        assert_eq!(fg_of("问"), Some(body), "用户那一句落二档正文色");
        assert_eq!(fg_of("答"), Some(body), "答复同样是二档正文色");
    }

    fn row_of(buffer: &ratatui::buffer::Buffer, y: u16, width: u16) -> String {
        (0..width).map(|x| buffer[(x, y)].symbol().to_string()).collect()
    }

    #[test]
    fn version_sits_at_bottom_right_without_sha() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        let row = row_of(terminal.backend().buffer(), 0, 60);
        assert!(row.trim_end().ends_with(footer_version().as_str()), "右下角应是版本号：{row:?}");
        assert!(row.contains(env!("CARGO_PKG_VERSION")), "版本号要在：{row:?}");
        assert!(!row.contains(env!("RUMI_GIT_SHA")), "不再外显构建 sha：{row:?}");
    }

    #[test]
    fn bottom_row_puts_cwd_left_and_version_right() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        ui.cwd_label = "~/Documents/GitHub/rumi".into();
        let mut terminal = Terminal::new(TestBackend::new(60, 1)).unwrap();
        terminal.draw(|frame| draw_footer_hint(frame, frame.area(), &mut ui)).unwrap();
        let row = row_of(terminal.backend().buffer(), 0, 60);
        assert!(row.trim_start().starts_with("~/Documents/GitHub/rumi"), "左下角是工作目录：{row:?}");
        assert!(row.trim_end().ends_with(footer_version().as_str()), "右下角还是版本号：{row:?}");
        let after = row.split("~/Documents/GitHub/rumi").nth(1).unwrap_or_default();
        assert!(after.starts_with(' ') && after.trim_start().starts_with(&format!("v{}", env!("CARGO_PKG_VERSION"))), "目录与版本号之间至少隔 1 格：{row:?}");
    }

    #[test]
    fn cwd_fit_keeps_the_tail_and_cuts_on_a_segment_boundary() {
        let label = "~/Documents/GitHub/rumi";
        assert_eq!(cwd_fit(label, 40), label, "放得下就原样");
        let cut = cwd_fit(label, 12);
        assert!(cut.starts_with('…') && cut.ends_with("/rumi"), "截断保留尾部并落在段边界：{cut}");
        assert!(UnicodeWidthStr::width(cut.as_str()) <= 12, "不超过可用宽：{cut}");
        assert_eq!(cwd_fit(label, 0), "", "没空间就不画");
    }

    #[test]
    fn full_draw_puts_version_on_the_last_row() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        assert!(row_of(buffer, 11, 60).trim_end().ends_with(footer_version().as_str()), "末行右端是版本号");
        assert!(!row_of(buffer, 0, 60).contains(&format!("v{}", env!("CARGO_PKG_VERSION"))), "顶部不放版本号");
    }

    #[test]
    fn candidates_float_above_the_input_box() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        ui.hosts = Some(Vec::new());
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let rows = |t: &Terminal<TestBackend>| (0..12).map(|r| row_of(t.backend().buffer(), r, 60)).collect::<Vec<_>>();
        assert!(!rows(&terminal).iter().any(|r| r.contains("/clear")), "不敲 / 就不浮候选");
        ui.input = "/".into();
        ui.refresh_candidates();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let shown = rows(&terminal);
        let top_rule = shown.iter().position(|r| r.starts_with("───")).expect("有顶线");
        let bot_rule = shown.iter().rposition(|r| r.starts_with("───")).expect("有底线");
        assert!(top_rule >= 2 && shown[top_rule - 1].trim().is_empty() && shown[top_rule - 2].trim().is_empty(), "候选列表打开时顶线上方统一空 2 行：{shown:?}");
        let clear_row = shown.iter().position(|r| r.contains("/clear")).expect("输入 / 后浮出命令候选");
        assert!(clear_row > top_rule && clear_row < bot_rule, "候选列表融入两线框内：{shown:?}");
        // 名字列固定宽度：长短名字后面的说明都从同一列起（行里是纯文本，前段全 ASCII，下标＝列号）。
        let clear = &shown[clear_row];
        let compact = shown.iter().find(|r| r.contains("/compact")).unwrap();
        assert_eq!(clear.find('清').unwrap(), 34, "说明从固定列起（2 列提示符 + 28 列名字列 + 4 列空）：{clear:?}");
        assert_eq!(compact.find('压').unwrap(), clear.find('清').unwrap(), "长短名字后面的说明对齐：{compact:?}");
        assert!(shown[11].contains('v'), "底栏版本号仍在最后一行（候选把它上面的东西顶上去，不是盖掉）");
    }

    #[test]
    fn session_tokens_show_the_context_size_in_the_footer_and_animate_to_a_new_value() {
        use ratatui::{backend::TestBackend, Terminal};
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(120_000), "120.0K");
        assert_eq!(format_tokens(1_500_000), "1.5M");
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "~/repos/rumi".into());
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let footer = |t: &Terminal<TestBackend>| row_of(t.backend().buffer(), 11, 60);
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(!footer(&terminal).contains('K'), "还没调过模型时底栏不写 token");
        // 最近一次调用的输入 token（不是累加）；`output` 不参与这个数。
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.input_tokens = 500_000; s.output_tokens = 9_000; s.context_tokens = 120_000; }
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(footer(&terminal).contains(" 0 "), "新值到达那一帧从 0 开始缓动：{:?}", footer(&terminal));
        std::thread::sleep(Duration::from_millis(160));
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let mid = footer(&terminal);
        assert!(mid.contains('K') && !mid.contains("120.0K"), "中间帧正在往新值走（ease-out）：{mid:?}");
        std::thread::sleep(Duration::from_millis(300));
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let footer = footer(&terminal);
        assert!(footer.contains("120.0K"), "到点对齐到当次上下文长度，不是会话累加：{footer:?}");
        assert!(footer.trim_end().ends_with(footer_version().as_str()), "版本号仍在最右：{footer:?}");
        let (ti, vi) = (footer.find("120.0K").unwrap(), footer.find(footer_version().as_str()).unwrap());
        assert!(ti < vi, "token 在版本号左侧、同属右对齐的状态带：{footer:?}");
        assert!(footer.starts_with(" ~/repos/rumi"), "左侧仍是工作目录：{footer:?}");
        assert!(row_of(terminal.backend().buffer(), 8, 60).chars().all(|c| c == '─'), "输入框上方横线整宽、不挂仪表");
        assert!(ui.token_anim_running(), "数字停下后仍在保持期内，继续保持重绘");
    }

    #[test]
    fn context_tokens_come_back_right_after_a_restart() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "~/repos/rumi".into());
        // 模拟重启：历史里带回来的上下文长度，动画起点就等于它（不播增长动画）。
        { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = 93_200; }
        ui.token_anim = Some(TokenAnim { from: 93_200, to: 93_200, started: Instant::now() });
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let footer = row_of(terminal.backend().buffer(), 11, 60);
        assert!(footer.contains("93.2K"), "重启后第一帧就有上次的数，不等下一轮：{footer:?}");
    }

    #[test]
    fn hints_show_up_as_transcript_lines() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), ".".into());
        ui.push_hint("已复制 12 字");
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..10u16 {
            let mut x = 0u16;
            while x < 60 { let s = buffer[(x, y)].symbol(); text.push_str(s); x += UnicodeWidthStr::width(s).max(1) as u16; }
            text.push('\n');
        }
        assert!(text.contains("已复制 12 字"), "提示作为对话流里的一行出现：{text:?}");
    }

    /// n 轮很短的一问一答（供「视口下方藏着几轮」这类测试用）。
    fn short_rounds(n: usize) -> Vec<Entry> {
        (0..n).flat_map(|i| [
            Entry::User { text: format!("问{i}") },
            Entry::Assistant { text: format!("答{i}") },
        ]).collect()
    }

    #[test]
    fn jump_pill_waits_for_ten_turns_below() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), ".".into());
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        ui.entries = short_rounds(9);
        ui.scroll_from_bottom = usize::MAX / 2;
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        assert!(ui.jump_hit.is_none(), "9 轮滚到顶，视口下方不够 10 轮 → 不出按钮");
        ui.entries = short_rounds(13);
        ui.scroll_from_bottom = usize::MAX / 2;
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        assert!(ui.jump_hit.is_some(), "12 轮滚到顶，下面还藏着 10 轮 → 出按钮");
    }

    #[test]
    fn scrolled_transcript_shows_jump_to_latest_pill() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), ".".into());
        let body: String = (0..40).map(|i| format!("行{i}")).collect::<Vec<_>>().join("\n");
        let mut entries = vec![Entry::User { text: "q".into() },
                          Entry::Assistant { text: body }];
        entries.extend(short_rounds(10));
        ui.entries = entries;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        assert!(ui.jump_hit.is_none(), "贴底时不该出现回到最新按钮");
        ui.scroll_from_bottom = usize::MAX / 2; // 滚到顶：下面还有 10 轮 → 出按钮
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut row = String::new();
        let mut x = 0u16;
        while x < 60 {
            let symbol = buffer[(x, 11)].symbol();
            row.push_str(symbol);
            x += UnicodeWidthStr::width(symbol).max(1) as u16;
        }
        let row_of = |y: u16| { let mut r = String::new(); let mut x = 0u16;
            while x < 60 { let symbol = buffer[(x, y)].symbol(); r.push_str(symbol); x += UnicodeWidthStr::width(symbol).max(1) as u16; } r };
        let (r0, r1, lo, hi) = ui.jump_hit.expect("按钮命中区没记下来");
        assert_eq!((r1 - r0, hi - lo), (4, 15), "4 行（上 2 空白 + 按钮 + 下 1 空白）× 15 列（左右各 3 格空白 + 9 格按钮）：{r0}..{r1} {lo}..{hi}");
        let btn_row = r0 + 2;
        assert!(row_of(btn_row).contains('↓'), "第 3 行是箭头：{:?}", row_of(btn_row));
        assert!(!row_of(btn_row).contains("回到最新"), "按钮不带文字");
        // 按钮本体只占一行：按钮行带 accent 底色（不与 code_bg 撞色），箭头黑字，上下空白与左右各 3 格都是终端默认背景。
        let bg = ui.palette.accent;
        let clear = Color::Reset;
        let midx = (lo + hi) / 2;
        assert_eq!(buffer[(midx, btn_row)].bg, bg, "按钮行是按钮底色");
        assert_eq!(buffer[(midx, btn_row)].fg, ui.palette.ink, "箭头用黑字，压在带底色内容上也看得穿");
        assert_ne!(bg, ui.palette.code_bg, "按钮底色不得与行内代码底色撞色");
        for r in [r0, r0 + 1, r1 - 1] {
            assert_eq!(buffer[(midx, r)].symbol(), " ", "第 {r} 行是空白");
            assert_eq!(buffer[(midx, r)].bg, clear, "第 {r} 行空白是终端默认背景");
        }
        for c in [lo, lo + 1, lo + 2, hi - 3, hi - 2, hi - 1] { assert_eq!(buffer[(c, btn_row)].bg, clear, "第 {c} 列应是背景色空白"); }
        assert_eq!(buffer[(lo + 3, btn_row)].bg, bg, "第 4 列才是按钮底色起点");
        assert_eq!((lo, hi, hi - lo), (22, 37, 15), "底部居中：22..37");
        assert_eq!(r1 as usize, 12, "贴到底：块的最后一行就是屏幕最后一行");
        let (left, right) = (lo as i32, 60 - hi as i32);
        assert!((left - right).abs() <= 1, "按钮应水平居中：left={left} right={right}");
        ui.scroll_from_bottom = 0;
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        assert!(ui.jump_hit.is_none(), "跳回底部后按钮应消失");
    }

    #[test]
    fn jump_pill_covers_colored_content_and_clears_its_margin() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), ".".into());
        // 每行都是一段长行内代码（带 code_bg）：按钮块整块压在带底色的内容上。
        let code = format!("`{}`", "x".repeat(52));
        let mut entries = vec![Entry::User { text: "q".into() },
                          Entry::Assistant { text: (0..30).map(|_| code.clone()).collect::<Vec<_>>().join("\n") }];
        entries.extend(short_rounds(10));
        ui.entries = entries;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        ui.scroll_from_bottom = usize::MAX / 2; // 滚到顶：下方还有 10 轮 → 浮按钮，视口里是行内代码那段
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let (r0, r1, lo, hi) = ui.jump_hit.expect("按钮命中区没记下来");
        let (pill, code_bg, clear) = (ui.palette.accent, ui.palette.code_bg, Color::Reset);
        let probe = 29u16; // 既在按钮块内（22..37），也在行内代码底色内
        assert!(lo <= probe && probe < hi, "探针列应在块内：{lo}..{hi}");
        // 证据：块正上方那一行同一列确实压着 code_bg 的行内代码。
        assert_eq!(buffer[(probe, r0 - 1)].bg, code_bg, "块正上方是带底色的行内代码");
        // 块内：四行全盖掉底下的底色——按钮行只有按钮是 accent，其余（含左侧 3 格）抹回终端默认背景。
        for r in r0..r1 {
            for c in lo..hi {
                let want = if r == r0 + 2 && c >= lo + 3 && c < hi - 3 { pill } else { clear };
                assert_eq!(buffer[(c, r)].bg, want, "({c},{r}) 应被按钮块覆盖：want={want:?}");
            }
        }
        assert_eq!(buffer[(lo - 1, r0 + 2)].bg, code_bg, "块左侧那一列底色仍在，说明只抹了块内");
    }

    #[test]
    fn user_bubble_runs_the_same_inline_pipeline_as_markdown() {
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let ui = UiState::new(p, "tester".into(), ".".into());
        let spans = user_bubble_spans(&ui, "看 #7EC4E8 和 {{已卡住}} 这两个", &p, None);
        assert!(spans.iter().any(|s| s.content.as_ref() == "██" && s.style.fg == Some(ratatui::style::Color::Rgb(126, 196, 232))),
                "用户气泡里的颜色字面量也要出色块");
        assert!(spans.iter().any(|s| s.content.as_ref() == " 已卡住 " && s.style.bg.is_some()), "模板记号也要生效");
    }

    #[test]
    fn a_pasted_image_tag_in_the_user_bubble_links_to_the_clipboard_file() {
        let dir = std::env::temp_dir().join(format!("rumi-imgtag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("clipboard-51.png");
        std::fs::write(&png, b"x").unwrap();
        std::fs::write(dir.join("note.md"), b"# not an image").unwrap();
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let ui = UiState::new(p, "tester".into(), ".".into());
        let text = "看这个 [图片 clipboard-51.png] 和 [图片 gone.png] 还有 [图片 note.md]";
        let lines = markdown::wrap_link_lines(user_bubble_spans(&ui, text, &p, Some(&dir)), 200, 0);
        let webs: Vec<_> = lines.iter().flat_map(|l| l.web.iter().map(|(_, _, u)| u.to_string())).collect();
        assert_eq!(webs, vec![png.display().to_string()], "只有真在缓存目录里的图才成链接，且指向那个文件");
        let shown: String = lines.iter().flat_map(|l| l.line.spans.iter().map(|s| s.content.to_string())).collect();
        assert_eq!(shown, text, "文字一个字符都不能少，占位文本仍是原样");
        // 命中的列段也要对上：链接覆盖的正是 `[图片 clipboard-51.png]` 那一段。
        let (start, end) = lines.iter().flat_map(|l| l.web.clone()).next().map(|(a, b, _)| (a, b)).unwrap();
        let width = |s: &str| UnicodeWidthStr::width(s) as u16;
        assert_eq!(start, width("看这个 "));
        assert_eq!(end, width("看这个 [图片 clipboard-51.png]"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resize_schedules_one_follow_up_repaint() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        assert!(ui.resync_at.is_none(), "平时不定重排补画的闹钟");
        super::super::note_resize(&mut ui);
        let at = ui.resync_at.expect("重排后要补一次清屏＋全量重画");
        let left = at.saturating_duration_since(Instant::now());
        assert!(left <= super::super::RESYNC_DELAY, "补画时刻就在 RESYNC_DELAY 之内：{left:?}");
        assert!(left > Duration::ZERO, "是往后定闹钟，不是立刻重画（立刻那一帧 ratatui 自己会清）");
        assert_eq!(ui.resync_left, super::super::RESYNC_LEFT, "首补之后还要隔一会儿再补几次（折行时刻拿不准）");
    }

    #[test]
    fn edge_repaint_writes_every_cell_including_the_blank_ones() {
        use ratatui::{Terminal, backend::CrosstermBackend};
        #[derive(Clone)]
        struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.borrow_mut().extend_from_slice(b); Ok(b.len()) }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.entries.push(Entry::User { text: "问一句".into() });
        let sink = Sink(std::rc::Rc::new(std::cell::RefCell::new(Vec::new())));
        let mut terminal = Terminal::new(CrosstermBackend::new(sink.clone())).unwrap();
        terminal.draw(|f| draw(f, &mut ui)).unwrap();
        sink.0.borrow_mut().clear();
        // 普通一帧：内容没变，几乎什么都不写。
        terminal.draw(|f| draw(f, &mut ui)).unwrap();
        let plain = sink.0.borrow().len();
        sink.0.borrow_mut().clear();
        super::super::force_full_cells(&mut terminal);
        terminal.draw(|f| draw(f, &mut ui)).unwrap();
        let full = sink.0.borrow().len();
        assert!(full > plain * 3, "整屏重写要真把整屏写出去：full={full} plain={plain}");
        let spaces = sink.0.borrow().iter().filter(|b| **b == b' ').count();
        assert!(spaces > 200, "空格（空白格）也得写出去，不然屏上旧字擦不掉：{spaces}");
    }

    #[test]
    fn wheel_at_the_edge_asks_for_a_full_repaint() {
        use crossterm::event::MouseEventKind;
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // 中段滚动：对话流自己滚得动 → 只写增量（每帧全量重写会闪）。
        ui.scroll_max = 30;
        ui.scroll_from_bottom = 9;
        super::super::handle_mouse(MouseEventKind::ScrollUp, 10, 5, &mut ui, &tx);
        assert!(!ui.want_repaint, "滚得动就不重写");
        assert_eq!(ui.scroll_from_bottom, 9 + super::super::WHEEL_STEP);
        // 贴顶了还往上滚：对话流滚不动 → 全量重写，把可能被终端滚走的视图拉回来。
        ui.want_repaint = false;
        ui.scroll_from_bottom = 30;
        super::super::handle_mouse(MouseEventKind::ScrollUp, 10, 5, &mut ui, &tx);
        assert!(ui.want_repaint, "到顶还滚要全量重写");
        // 贴底了还往下滚：同样要重写（到底了不做早退，否则终端滚回去就回不来）。
        ui.want_repaint = false;
        ui.scroll_from_bottom = 0;
        super::super::handle_mouse(MouseEventKind::ScrollDown, 10, 5, &mut ui, &tx);
        assert!(ui.want_repaint, "到底还滚要全量重写");
        assert_eq!(ui.scroll_from_bottom, 0, "到底就不往下滚了");
        // 中段往下滚（还有余量）：不重写。
        ui.want_repaint = false;
        ui.scroll_from_bottom = 15;
        super::super::handle_mouse(MouseEventKind::ScrollDown, 10, 5, &mut ui, &tx);
        assert!(!ui.want_repaint, "往下有余量时不重写");
        assert_eq!(ui.scroll_from_bottom, 15 - super::super::WHEEL_STEP);
        // 普通的左键点击不触发全量重写。
        ui.want_repaint = false;
        super::super::handle_mouse(MouseEventKind::Down(crossterm::event::MouseButton::Left), 0, 0, &mut ui, &tx);
        assert!(!ui.want_repaint, "点一下不必重写");
    }

    #[test]
    fn choice_clicks_send_the_whole_sentence_only_while_the_reply_is_latest() {
        use crossterm::event::{MouseButton, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};
        let md = "要现在升级吗？\n\n- [**升级**：装好新版本并重启当前会话](rumi-choice)\n- [**暂不**：保持现状，之后再说](rumi-choice)";
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "tester".into(), ".".into());
        ui.entries = vec![Entry::User { text: "问".into() }, Entry::Assistant { text: md.into() }];
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let full = "rumi-choice:升级：装好新版本并重启当前会话";
        let hit = ui.link_hits.iter().find(|h| h.path.as_ref() == full).map(|h| (h.row, h.col, h.end)).expect("最新回复里的关键词要可点");
        assert_eq!(hit.2 - hit.1, 4, "命中区只覆盖关键词（4 列），不是整句");
        assert!(ui.link_hits.iter().any(|h| h.path.as_ref() == "rumi-choice:暂不：保持现状，之后再说"), "其他选项带自己的整句");
        let cell = &terminal.backend().buffer()[(hit.1, hit.0)];
        assert_eq!(cell.bg, ui.palette.accent, "默认高亮第 1 项：整项用 accent 底");
        assert_eq!(cell.fg, ui.palette.ink, "默认高亮第 1 项：文字用 ink 深色");
        assert!(cell.modifier.contains(Modifier::BOLD), "高亮结论词加粗");
        let rest = &terminal.backend().buffer()[(hit.1 + 4, hit.0)];
        assert_eq!(rest.bg, ui.palette.accent, "高亮项描述同底色");
        assert_eq!(rest.fg, ui.palette.ink, "高亮项描述用 ink 深色");
        assert!(!rest.modifier.contains(Modifier::UNDERLINED), "描述不带下划线");
        // 点在关键词后面的普通正文上不算选项。
        super::super::handle_mouse(MouseEventKind::Down(MouseButton::Left), hit.1 + 4, hit.0, &mut ui, &tx);
        super::super::handle_mouse(MouseEventKind::Up(MouseButton::Left), hit.1 + 4, hit.0, &mut ui, &tx);
        assert!(ui.pending_choice.is_none(), "普通正文不触发选项");
        // 点在关键词上：左键按下再在同一格松开（没拖动）＝一次点击；待发的是整句而不是关键词。
        super::super::handle_mouse(MouseEventKind::Down(MouseButton::Left), hit.1, hit.0, &mut ui, &tx);
        super::super::handle_mouse(MouseEventKind::Up(MouseButton::Left), hit.1, hit.0, &mut ui, &tx);
        assert_eq!(ui.pending_choice.as_deref(), Some("升级：装好新版本并重启当前会话"), "点关键词发回整句");
        // 下一句已经进来（点击发送／手打回复都一样）：旧这组立即失活，压灰且不再有命中。
        ui.pending_choice = None;
        ui.entries.push(Entry::User { text: "升级：装好新版本并重启当前会话".into() });
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.link_hits.iter().all(|h| !h.path.starts_with("rumi-choice:")), "选过就失活：{:?}", ui.link_hits.iter().map(|h| h.path.to_string()).collect::<Vec<_>>());
        let buf = terminal.backend().buffer();
        let (row_y, col_x) = (0..buf.area.height)
            .find_map(|y| {
                let mut col = 0u16;
                while col < buf.area.width {
                    if buf[(col, y)].symbol() == "升" && col + 4 < buf.area.width && buf[(col + 4, y)].symbol() == "：" {
                        return Some((y, col));
                    }
                    col += 1;
                }
                None
            })
            .expect("能定位到已选第一项的「升」字");
        let cell = &buf[(col_x, row_y)];
        assert_eq!(cell.fg, ui.palette.self_corner, "已选结论词保留纯白高亮");
        assert_eq!(cell.underline_color, Color::Reset, "不发 SGR 58 underline_color");
        assert!(cell.modifier.contains(Modifier::BOLD | Modifier::UNDERLINED), "已选结论词高亮且下划线");
        assert!(!cell.modifier.contains(Modifier::CROSSED_OUT), "不再使用删除线");
        let rest_after = &buf[(col_x + 4, row_y)];
        assert_eq!(rest_after.fg, ui.palette.dim, "已选描述保持暗色");
        assert!(!rest_after.modifier.contains(Modifier::UNDERLINED), "已选描述不带下划线");
        // 未选的第二项「暂不」：灰色无下划线。
        let (u_row, u_col) = (0..buf.area.height)
            .find_map(|y| {
                let mut col = 0u16;
                while col < buf.area.width {
                    if buf[(col, y)].symbol() == "暂" && col + 4 < buf.area.width && buf[(col + 4, y)].symbol() == "：" {
                        return Some((y, col));
                    }
                    col += 1;
                }
                None
            })
            .expect("能定位到未选第二项的「暂」字");
        let u_cell = &buf[(u_col, u_row)];
        assert_eq!(u_cell.fg, ui.palette.dim, "未选结论词灰色");
        assert!(!u_cell.modifier.contains(Modifier::UNDERLINED), "未选无下划线");
        // 生成中（流式输出）同样不可点、不进待发。
        ui.running = true;
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.link_hits.iter().all(|h| !h.path.starts_with("rumi-choice:")));
        let groups = reply_groups(&ui.entries, true);
        assert!(groups.iter().all(|g| !g.choices_live), "生成中一律不可点");
    }

    #[test]
    fn approval_is_inside_input_box_with_top_gap_and_arrow_selection() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{Terminal, backend::TestBackend};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), "/tmp".into());
        ui.pending_approval = Some(crate::approval::Prompt {
            id: 1,
            title: "允许执行 shell？".into(),
            detail: "git status".into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.input_cursor.is_none(), "弹窗期间不显示输入光标");
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..16).map(|y| {
            let mut s = String::new();
            let mut x = 0u16;
            while x < 60 {
                let sym = buf[(x, y)].symbol();
                s.push_str(sym);
                x += UnicodeWidthStr::width(sym).max(1) as u16;
            }
            s
        }).collect();
        let top_rule = rows.iter().position(|r| r.starts_with("───")).expect("有顶线");
        let bot_rule = rows.iter().rposition(|r| r.starts_with("───")).expect("有底线");
        assert!(top_rule >= 2 && rows[top_rule - 1].trim().is_empty() && rows[top_rule - 2].trim().is_empty(), "顶线上方统一空 2 行：{rows:?}");
        let inside = rows[top_rule + 1..bot_rule].join("\n");
        assert!(inside.contains("允许执行 shell？") && inside.contains("git status"), "标题和命令融入两线框内：{inside}");
        assert!(inside.contains("A. 允许一次") && inside.contains("B. 本会话都允许") && inside.contains("C. 拒绝"), "统一 A/B/C 前缀：{inside}");
        assert!(!inside.contains("[y]") && !inside.contains("[a]") && !inside.contains("[n]"), "不再显示快捷键：{inside}");
        // 按键：y 不再生效，↑/↓ 切换，Enter 确认。
        super::super::app::handle_approval_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &mut ui);
        assert!(ui.approval_reply.is_none(), "不再支持 y 快捷键");
        super::super::app::handle_approval_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut ui);
        assert_eq!(ui.approval_idx, 1);
        super::super::app::handle_approval_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ui);
        assert_eq!(ui.approval_reply, Some(crate::approval::Decision::AllowSession));
    }

    #[test]
    fn backdrop_renders_text_as_same_color_skeleton_blocks_keeping_spaces_clear() {
        let palette = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let body = Style::default().fg(palette.body);
        let peer = Style::default().fg(palette.peer).add_modifier(Modifier::BOLD);
        assert_eq!(backdrop_style(body, &palette), Style::default().fg(palette.code_bg).bg(palette.code_bg), "骨架条统一用 code_bg");
        assert_eq!(backdrop_style(peer, &palette), Style::default().fg(palette.code_bg).bg(palette.code_bg), "标题也不再抢镜");
        let sk = skeleton_spans(vec![Span::styled("  你好 world  ", body)], &palette);
        assert_eq!(sk.len(), 3, "只保留 [行首缩进, 整条骨架, 行尾留白]：{sk:?}");
        assert_eq!(sk[0].style.bg, None, "行首缩进不填色");
        assert_eq!(sk[1].style.bg, Some(palette.code_bg), "中间空格不断开，画成一整条");
        assert_eq!(UnicodeWidthStr::width(sk[1].content.as_ref()), 10, "宽度等于「你好 world」显示宽");
        assert_eq!(sk[2].style.bg, None, "行尾留白不填色");
    }

    #[test]
    fn skeleton_adds_one_blank_between_lines_and_two_between_paragraphs() {
        use ratatui::{backend::TestBackend, Terminal};
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let mut ui = UiState::new(p, "t".into(), ".".into());
        ui.entries = vec![Entry::Assistant { text: "第一行\n第二行\n\n新段第一行".into() }];
        let mut terminal = Terminal::new(TestBackend::new(40, 36)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, true)).unwrap();
        let buf = terminal.backend().buffer();
        let is_bar = |y: u16| (0..40u16).any(|x| buf[(x, y)].bg == p.code_bg);
        let bar_rows: Vec<u16> = (0..36u16).filter(|&y| is_bar(y)).collect();
        // 预期：[发言人名, 空1, 第一行, 空1, 第二行, 空2, 新段第一行]
        assert!(bar_rows.len() >= 4, "至少画出 4 条骨架条：{bar_rows:?}");
        assert_eq!(bar_rows[1] - bar_rows[0], 2, "行与行之间隔 1 行空白：{bar_rows:?}");
        assert_eq!(bar_rows[2] - bar_rows[1], 2, "行与行之间隔 1 行空白：{bar_rows:?}");
        assert_eq!(bar_rows[3] - bar_rows[2], 3, "段落之间隔 2 行空白：{bar_rows:?}");
        // 即使骨架屏空行撑满视口，面板打开后新发的消息也必须完整显示在底部。
        ui.panel.opened_at_entry = Some(ui.entries.len());
        ui.entries.push(Entry::User { text: "新发消息".into() });
        ui.entries.push(Entry::Assistant { text: "新回复".into() });
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, true)).unwrap();
        let buf2 = terminal.backend().buffer();
        let rows2: String = (0..36u16)
            .map(|y| (0..40u16).map(|x| buf2[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows2.contains("新发消息") || rows2.contains("新 发 消 息"), "新发消息必须可见：{rows2}");
        assert!(rows2.contains("新回复") || rows2.contains("新 回 复"), "新回复必须可见：{rows2}");
        assert!(rows2.contains("以上为历史对话") || rows2.contains("以 上 为 历 史 对 话"), "骨架屏与新消息之间要有分隔线：{rows2}");
        let lines2: Vec<&str> = rows2.lines().collect();
        let div_y = lines2.iter().position(|r| r.contains("以上为历史对话") || r.contains("以 上 为 历 史 对 话")).unwrap();
        let is_blank = |s: &str| s.trim_matches([' ', '│', '┃', '▏']).is_empty();
        assert!(div_y >= 2 && is_blank(lines2[div_y - 1]) && is_blank(lines2[div_y - 2]), "分隔线上方留 2 行空白：{lines2:?}");
        assert!((0..40u16).all(|x| buf2[(x, div_y as u16 - 1)].bg != p.code_bg), "分隔线上方第 1 行不能是骨架条");
        assert!((0..40u16).all(|x| buf2[(x, div_y as u16 - 2)].bg != p.code_bg), "分隔线上方第 2 行不能是骨架条");
        assert!(lines2[div_y + 1..div_y + 11].iter().all(|r| is_blank(r)), "分隔线下方留 10 行空白：{lines2:?}");
    }

}
