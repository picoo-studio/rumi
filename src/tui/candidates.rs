//! 输入框上方的候选：一个机制两种来源——第一段是斜杠命令（从内嵌 README「用法速览」抽，与 `/help` 同源），
//! 第二段是参数：`/land` 的 host（`session::land_hosts()`，跟 `rumi land` 空参、`/land` 空参同一份清单）、
//! `/model` 的模型（网关 `/models`，启动时拿的那份）。

use std::sync::OnceLock;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::UiState;
use super::links::LinkSpan;
use super::paint::{PROMPT, fit};
use super::markdown;

/// 输入框浮着的一条候选：`label` 是名（命令带用法尾巴），`detail` 是说明，`insert` 是选定后整段填回的输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate { pub(super) label: String, pub(super) detail: String, pub(super) insert: String }

/// 一条斜杠命令：命令名、用法尾巴、说明。
struct SlashCmd { cmd: String, usage: String, desc: String }

impl SlashCmd {
    /// 候选里的名字：命令名＋用法尾巴（`/land <host> [--port <端口>]`）。
    fn label(&self) -> String { if self.usage.is_empty() { self.cmd.clone() } else { format!("{} {}", self.cmd, self.usage) } }
    /// 上面的名字占多少列（不分配字符串，算列宽用）。
    fn label_width(&self) -> usize { UnicodeWidthStr::width(self.cmd.as_str()) + if self.usage.is_empty() { 0 } else { 1 + UnicodeWidthStr::width(self.usage.as_str()) } }
}

/// 命令清单：只解析一次（README 是 `include_str!` 编进来的，不在每帧/每键重解析）。
fn slash_commands() -> &'static [SlashCmd] {
    static CMDS: OnceLock<Vec<SlashCmd>> = OnceLock::new();
    CMDS.get_or_init(|| {
        let md = include_str!("../../README.md");
        let section = md.split_once("## 用法速览").map(|(_, tail)| tail).unwrap_or(md);
        let body = section.split("\n## ").next().unwrap_or(section);
        let mut out = Vec::new();
        for line in body.lines() {
            let Some(rest) = line.trim_start().strip_prefix("- `") else { continue };
            let Some((head, tail)) = rest.split_once('`') else { continue };
            let (cmd, usage) = head.split_once(' ').map_or((head, ""), |(c, u)| (c, u.trim()));
            if !cmd.starts_with('/') { continue; }
            let desc = tail.split_once('—').map_or("", |(_, d)| d.trim());
            out.push(SlashCmd { cmd: cmd.to_string(), usage: usage.to_string(), desc: desc.to_string() });
        }
        out
    })
}

/// 输入第一段以 `/` 开头时的命令候选（prefix 过滤）；带了空格就不算命令段了。
fn cmd_candidates(input: &str) -> Vec<Candidate> {
    if input.contains(' ') || input.contains('\n') || !input.starts_with('/') { return Vec::new(); }
    slash_commands().iter().filter(|c| c.cmd.starts_with(input)).map(|c| Candidate { label: c.label(), detail: c.desc.clone(), insert: format!("{} ", c.cmd) }).collect()
}

/// 是不是在某个命令的参数段（第二段：那一段的候选是参数值而不是命令本身）。
/// `<cmd> `（刚敲完空格）或 `<cmd> <已打一半>`（还没敲空格）算；敲到第三段就不算了。
fn arg_stage(input: &str, cmd: &str) -> bool {
    let toks: Vec<&str> = input.split_whitespace().collect();
    match toks.len() {
        1 => toks[0] == cmd && input.ends_with(' '),
        2 => toks[0] == cmd && !input.ends_with(' '),
        _ => false,
    }
}

/// 是不是在 `/land` 的第二段（那一段的候选是 host 而不是命令）。
fn host_stage(input: &str) -> bool { arg_stage(input, "/land") }

/// 是不是在 `/model` 的第二段（候选是模型清单）。
fn model_stage(input: &str) -> bool { arg_stage(input, "/model") }

/// `/land` 第二段的候选：别名 + 地址；补全不加尾空格，方便接着敲 `--port`。
fn host_candidates(input: &str, hosts: &[crate::session::LandHost]) -> Vec<Candidate> {
    let prefix = input.split_whitespace().nth(1).unwrap_or("");
    hosts.iter().filter(|h| h.alias.starts_with(prefix)).map(|h| Candidate { label: h.alias.clone(), detail: h.detail(), insert: format!("/land {}", h.alias) }).collect()
}

/// `/model` 第二段的候选：id + 人看的名字（`display_name`）；id 或名字里含已打的一半就算命中
/// （`/model deepseek` 能浮出 `qwenwork-enterprise/deepseek-v4-pro`）；补全不加尾空格，补完直接回车。
fn model_candidates(input: &str, models: &[crate::models::ModelOption]) -> Vec<Candidate> {
    let typed = input.split_whitespace().nth(1).unwrap_or("").to_lowercase();
    models.iter()
        .filter(|m| m.id.to_lowercase().contains(&typed) || m.name.to_lowercase().contains(&typed))
        .map(|m| Candidate { label: m.id.clone(), detail: m.name.clone(), insert: format!("/model {}", m.id) })
        .collect()
}

/// 当前正在打的是不是一段 `@名字`（末尾 token 以 `@` 开头、里面还没空格）：返回（前缀文本, @ 后面已输入的部分）。
pub(super) fn at_stage(input: &str) -> Option<(String, String)> {
    if input.contains('\n') { return None; }
    let tok_start = input.rfind(char::is_whitespace).map_or(0, |i| i + input[i..].chars().next().map_or(1, |c| c.len_utf8()));
    let rest = input[tok_start..].strip_prefix('@')?;
    if rest.contains(char::is_whitespace) { return None; }
    Some((input[..tok_start].to_string(), rest.to_string()))
}

/// 当前正在打的是不是一段目标编号：返回（前缀文本, 数字）。
/// 两种写法都认：`#9`（`#` 后只打了数字）与 `9#`（数字后紧跟 `#`、`#` 在 token 末尾）；
/// 中文输入不带空格，`#` 常直接贴在文字后面（`按#1 做`／`把1#`），所以看的是最后一个 token 里的 `#`，不是 token 开头。
pub(super) fn hash_stage(input: &str) -> Option<(String, String)> {
    if input.contains('\n') { return None; }
    let tok_start = input.rfind(char::is_whitespace).map_or(0, |i| i + input[i..].chars().next().map_or(1, |c| c.len_utf8()));
    let tok = &input[tok_start..];
    let at = tok.rfind('#')?;
    let rest = &tok[at + 1..];
    if rest.is_empty() {
        // `1#`：`#` 在末尾，往前收一串数字当编号（`把12#` → 前缀「把」、数字「12」）；前面没数字（`#`／`按#`）＝刚开始打
        let rev: String = tok[..at].chars().rev().take_while(|c| c.is_ascii_digit()).collect();
        if !rev.is_empty() {
            let digits: String = rev.chars().rev().collect();
            return Some((input[..tok_start + at - digits.len()].to_string(), digits));
        }
        return Some((input[..tok_start + at].to_string(), String::new()));
    }
    if !rest.chars().all(|c| c.is_ascii_digit()) { return None; }
    Some((input[..tok_start + at].to_string(), rest.to_string()))
}

/// `#` 目标名册（`config::goals_file()` 指的那份；manas 的 `goals_board.py` 写）。
#[derive(serde::Deserialize)]
struct GoalFile { #[serde(default)] goals: Vec<GoalItem> }

#[derive(serde::Deserialize)]
struct GoalItem {
    id: i64,
    #[serde(default)] phase: String,
    #[serde(default)] title: String,
    #[serde(default)] rounds: i64,
    #[serde(default)] max_rounds: i64,
}

/// 阶段的中文说法（给用户看的词，不搬内部枚举名）。
fn phase_label(phase: &str) -> &str {
    match phase {
        "active" => "进行中",
        "blocked" => "已卡住",
        "paused" => "已暂停",
        "completed" => "已完成",
        "cleared" => "已清理",
        other => other,
    }
}

/// `#` 目标候选的说明模板（和 manas `notify.GOAL_LINE` 同款写法：`{{状态}}`＝徽章、`%%…%%`＝压灰，
/// 行里由 `markdown::inline` 解释）。**改样式／顺序只动这一行**；缺的段（没标题、非 active 没轮次）连空白一起去掉。
const GOAL_CAND_LINE: &str = "{{%(badge)s}} %(title)s  %%(%(rounds)s)%%";

/// 按 `GOAL_CAND_LINE` 填一条候选的说明：徽章、标题、轮次三样，缺的段连同前后空白去掉。
fn goal_cand_detail(badge: &str, title: &str, rounds: &str) -> String {
    let mut s = GOAL_CAND_LINE.replace("%(badge)s", badge);   // 模板里已写好 `{{…}}`，别包两层
    s = if title.is_empty() { s.replace(" %(title)s", "") } else { s.replace("%(title)s", title) };
    s = if rounds.is_empty() { s.replace("  %%(%(rounds)s)%%", "") } else { s.replace("%(rounds)s", rounds) };
    s.trim().to_string()
}

/// `#` 目标候选：按编号前缀过滤（`#` 空＝全列，卡住／暂停的照列）；按编号升序；说明按 `GOAL_CAND_LINE` 排。
fn goal_candidates_from(input: &str, path: &std::path::Path) -> Vec<Candidate> {
    let Some((prefix, typed)) = hash_stage(input) else { return Vec::new() };
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let Ok(file) = serde_json::from_slice::<GoalFile>(&bytes) else { return Vec::new() };
    let mut items: Vec<GoalItem> = file.goals.into_iter().filter(|g| g.id.to_string().starts_with(&typed)).collect();
    items.sort_by_key(|g| g.id);
    items.into_iter().map(|g| {
        let rounds = if g.phase == "active" && g.max_rounds > 0 {
            format!("{}/{} 轮", g.rounds, g.max_rounds)   // 括号写在模板里
        } else { String::new() };
        let detail = goal_cand_detail(phase_label(&g.phase), &g.title, &rounds);
        Candidate { label: format!("#{}", g.id), detail, insert: format!("{}#{} ", prefix, g.id) }
    }).collect()
}

fn goal_candidates(input: &str) -> Vec<Candidate> {
    crate::config::goals_file().map(|p| goal_candidates_from(input, &p)).unwrap_or_default()
}

/// `@` 名单文件（`config::mentions_file()` 指的那份；collab 的 `heartbeat` 写）。
#[derive(serde::Deserialize)]
struct MentionFile { #[serde(default)] agents: Vec<MentionAgent> }

/// 名单里的一条：只认要显示的四样（其余字段忽略，写多写少都不炸）。
#[derive(serde::Deserialize)]
struct MentionAgent {
    agent_id: String,
    #[serde(default)] host_type: String,
    #[serde(default)] effective_status: String,
    #[serde(default)] stale: bool,
    #[serde(default)] heartbeat_age_min: Option<f64>,
    #[serde(default)] capabilities: Vec<String>,
}

/// `@` 候选：按名字前缀过滤，**在线的排前面、心跳旧/离线的也列出来但标状态**（01-01 用户定：在线的不能因为
/// 没刷心跳就藏起来——有的 agent 没装周期自报，心跳只在它动手时才更新）；说明行写「主机·状态·心跳多久前·能力」。
fn mention_candidates_from(input: &str, path: &std::path::Path) -> Vec<Candidate> {
    let Some((prefix, typed)) = at_stage(input) else { return Vec::new() };
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let Ok(file) = serde_json::from_slice::<MentionFile>(&bytes) else { return Vec::new() };
    let typed_lc = typed.to_lowercase();
    let mut out: Vec<(bool, Candidate)> = file.agents.into_iter()
        .filter(|a| !a.agent_id.is_empty())
        .filter(|a| { let lc = a.agent_id.to_lowercase(); let tail = lc.rsplit(':').next().unwrap_or(&lc).to_string(); lc.starts_with(&typed_lc) || tail.starts_with(&typed_lc) })
        .map(|a| {
            let offline = a.stale || a.effective_status == "offline";
            let hb = match a.heartbeat_age_min { Some(m) if m < 1.0 => "刚".to_string(), Some(m) => format!("{} 分钟前", m.round() as i64), None => "?".to_string() };
            let status = if offline { "offline（心跳旧）".to_string() } else if a.effective_status.is_empty() { "online".to_string() } else { a.effective_status.clone() };
            let detail = format!("{} · {} · 心跳 {} · {}", if a.host_type.is_empty() { "?" } else { &a.host_type }, status, hb, a.capabilities.join(","));
            (offline, Candidate { label: format!("@{}", a.agent_id), detail, insert: format!("{}@{} ", prefix, a.agent_id) })
        }).collect();
    out.sort_by(|x, y| x.0.cmp(&y.0).then_with(|| x.1.label.cmp(&y.1.label)));   // 在线的排前面，其次按名字
    out.into_iter().map(|(_, c)| c).collect()
}

fn mention_candidates(input: &str) -> Vec<Candidate> {
    crate::config::mentions_file().map(|p| mention_candidates_from(input, &p)).unwrap_or_default()
}

/// 输入框上方的候选最多显示几行（多了在列表里滚，高亮那条一直在可视区）。
pub(super) const CAND_MAX: usize = 6;
/// 名字列与说明之间固定空几列（对齐后统一走它）。
const CAND_GAP: usize = 4;
/// 名字列再宽也要给说明留这么多列（窄屏时宁可截名字，不把说明挤没）。
const MIN_DETAIL_COLS: usize = 18;

/// 命令候选的名字列宽：按**整份命令清单**里最长的标签算，不随过滤变（打字时列不跳）。
fn cmd_label_col() -> usize { slash_commands().iter().map(SlashCmd::label_width).max().unwrap_or(0) }

/// 权限弹窗与 `rumi-choice` 选项区上方统一的留白行数。
pub(super) const CHOICE_TOP_GAP: usize = 2;

/// 统一的选项前缀：`0 -> "A. "`、`1 -> "B. "`、`2 -> "C. "`…（超过 Z 退回编号）。
pub(super) fn choice_prefix(idx: usize) -> String {
    if idx < 26 {
        format!("{}. ", (b'A' + idx as u8) as char)
    } else {
        format!("{}. ", idx + 1)
    }
}

/// 一条候选行：名字补到 `col` 列、隔 `CAND_GAP` 列后接说明（高亮那行整行 accent 底，不放下的就截断）。
/// 按列宽裁一把 spans（放不下的截断，不切半个字）：说明里可能有徽章／颜色段，不能按字节裁。
fn clip_spans(spans: Vec<LinkSpan>, max_w: usize) -> Vec<LinkSpan> {
    let (mut out, mut used) = (Vec::new(), 0usize);
    for sp in spans {
        let w = UnicodeWidthStr::width(sp.content.as_ref());
        if used + w <= max_w { used += w; out.push(sp); continue; }
        let mut cut = String::new();
        for ch in sp.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw > max_w { break; }
            used += cw; cut.push(ch);
        }
        if !cut.is_empty() { out.push(LinkSpan::styled(cut, sp.style)); }
        break;
    }
    out
}

pub(super) fn row_line(c: &Candidate, sel: bool, col: usize, indent: usize, width: usize, ui: &UiState) -> Line<'static> {
    let p = &ui.palette;
    let bg = |s: Style| if sel { s.bg(p.accent) } else { s };
    let (label_fg, detail_fg) = if sel { (p.ink, p.ink) } else { (p.body, p.dim) };
    let label = fit(&c.label, col);
    let label_w = UnicodeWidthStr::width(label.as_str());
    let detail_x = indent + col + CAND_GAP;
    let mut spans = vec![
        Span::styled(" ".repeat(indent), bg(Style::default())),
        Span::styled(label, bg(Style::default().fg(label_fg).add_modifier(Modifier::BOLD))),
        Span::styled(" ".repeat(col.saturating_sub(label_w) + CAND_GAP), bg(Style::default())),
    ];
    let mut used = detail_x;
    if !c.detail.is_empty() && detail_x < width {
        let raw = markdown::inline(ui, &c.detail, Style::default().fg(detail_fg));
        let clipped = clip_spans(raw, width - detail_x);
        for sp in clipped {
            // 选中行整行 accent 底＋ink 字；但带自己底色的段（状态徽章、行内代码）保留原样式，
            // 否则徽章底被高亮底盖掉、状态词就和背景融为一体。
            let st = if sel && sp.style.bg.is_none() { bg(Style::default().fg(p.ink)) } else { sp.style };
            used += UnicodeWidthStr::width(sp.content.as_ref());
            spans.push(Span::styled(sp.content.to_string(), st));
        }
    }
    if sel && used < width { spans.push(Span::styled(" ".repeat(width - used), bg(Style::default()))); }
    Line::from(spans)
}

/// 候选列表：贴在输入框上边框之上、跟输入文字左对齐，最多 `CAND_MAX` 行；
/// 名字列固定宽度（`UiState::cand_col`，按整份来源清单算，不随过滤变），说明从同一列起。
pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &UiState) {
    if ui.candidates.is_empty() || area.height == 0 { return; }
    let width = area.width as usize;
    let indent = UnicodeWidthStr::width(PROMPT).min(width);
    let col = ui.cand_col.min(width.saturating_sub(indent + CAND_GAP + MIN_DETAIL_COLS));
    let start = ui.cand_idx.saturating_sub(CAND_MAX - 1).min(ui.candidates.len().saturating_sub(CAND_MAX));
    // 头一行留空（`view::draw` 给的区高度 = 列表行数 + 1），候选从第二行起。
    let mut rows = vec![Line::default()];
    rows.extend(ui.candidates.iter().enumerate().skip(start).take(CAND_MAX).map(|(i, c)| row_line(c, i == ui.cand_idx, col, indent, width, ui)));
    frame.render_widget(Paragraph::new(rows), area);
}


impl UiState {
    /// 重算候选：输入变了就把高亮归零、解掉 Esc 的收起（打字又把它叫回来）；
    /// host 清单只读一次 ssh 配置，纯内存过滤，不碰磁盘。
    pub(super) fn refresh_candidates(&mut self) {
        if self.cand_input != self.input { self.cand_input = self.input.clone(); self.cand_hidden = false; self.cand_idx = 0; }
        let (cands, col) = if self.cand_hidden {
            (Vec::new(), self.cand_col)
        } else if at_stage(&self.input).is_some() {
            let cands = mention_candidates(&self.input);
            let col = cands.iter().map(|c| UnicodeWidthStr::width(c.label.as_str())).max().unwrap_or(0);
            (cands, col)
        } else if hash_stage(&self.input).is_some() {
            let cands = goal_candidates(&self.input);
            let col = cands.iter().map(|c| UnicodeWidthStr::width(c.label.as_str())).max().unwrap_or(0);
            (cands, col)
        } else if host_stage(&self.input) {
            let hosts = self.hosts.get_or_insert_with(crate::session::land_hosts);
            (host_candidates(&self.input, hosts), hosts.iter().map(|h| UnicodeWidthStr::width(h.alias.as_str())).max().unwrap_or(0))
        } else if model_stage(&self.input) {
            let cands = model_candidates(&self.input, &self.models);
            let col = cands.iter().map(|c| UnicodeWidthStr::width(c.label.as_str())).max().unwrap_or(0);
            (cands, col)
        } else {
            (cmd_candidates(&self.input), cmd_label_col())
        };
        self.candidates = cands;
        self.cand_col = col;
        self.cand_idx = self.cand_idx.min(self.candidates.len().saturating_sub(1));
    }

    /// `Tab`/`Shift+Tab`：在候选里循环挑一条（不立即改输入）。
    pub(super) fn cand_step(&mut self, d: isize) {
        if self.candidates.is_empty() { return; }
        self.cand_idx = (self.cand_idx as isize + d).rem_euclid(self.candidates.len() as isize) as usize;
    }

    /// `Tab`：把高亮那条补全进输入（不发送）；候选重新算（`/land` 补完自然变成 host 候选）。
    pub(super) fn complete_candidate(&mut self) -> bool {
        let Some(c) = self.candidates.get(self.cand_idx) else { return false };
        self.input = c.insert.clone();
        self.cursor = self.input.len();
        true
    }

    /// `Enter`：候选开着且补全会改到输入，就补进输入（这一下不发送，跟 `Tab` 一样）；
    /// 输入已经等于补全结果时返回 false，让 `Enter` 照常发送（`/land mac-studio` 这种补完再回车不能发不出去）。
    pub(super) fn accept_candidate(&mut self) -> bool {
        match self.candidates.get(self.cand_idx) {
            Some(c) if c.insert != self.input => self.complete_candidate(),
            _ => false,
        }
    }

    /// `Esc`：候选开着就只收候选（返回 true），别的事不动。
    pub(super) fn dismiss_candidates(&mut self) -> bool {
        if self.candidates.is_empty() { return false; }
        self.cand_hidden = true;
        self.candidates.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_pad_the_label_column_so_details_line_up() {
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let ui = UiState::new(p, "m".into(), ".".into());
        let short = Candidate { label: "/clear".into(), detail: "清空对话".into(), insert: "/clear ".into() };
        let long = Candidate { label: "/land <host> [--port <端口>]".into(), detail: "落下对端".into(), insert: "/land ".into() };
        let text = |l: &Line| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        let at = |s: &str, pat: &str| UnicodeWidthStr::width(&s[..s.find(pat).unwrap()]);
        let col = UnicodeWidthStr::width(long.label.as_str());
        let a = text(&row_line(&short, false, col, 2, 90, &ui));
        let b = text(&row_line(&long, false, col, 2, 90, &ui));
        assert_eq!(at(&a, "清空对话"), 2 + col + CAND_GAP, "短名字补空格，说明落到固定列");
        assert_eq!(at(&b, "落下对端"), 2 + col + CAND_GAP, "长名字占满列宽，说明也落到同一列");
        let sel = row_line(&short, true, col, 2, 90, &ui);
        assert!(sel.spans.iter().all(|s| s.style.bg == Some(p.accent)), "选中行连补的空格也带 accent 底");
        assert_eq!(UnicodeWidthStr::width(text(&sel).as_str()), 90, "选中行补满整行");
    }

    #[test]
    fn goal_candidate_row_renders_badge_like_the_notice_panel() {
        use ratatui::style::Color;
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let ui = UiState::new(p, "m".into(), ".".into());
        let c = Candidate { label: "#1".into(), detail: "{{已卡住}} 对齐线重构  %%(184/256 轮)%%".into(), insert: "#1 ".into() };
        let line = row_line(&c, false, 4, 2, 80, &ui);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("已卡住") && text.contains("对齐线重构") && text.contains("184/256 轮"), "{text}");
        assert!(!text.contains("{{") && !text.contains("%%"), "记号码不进正文：{text}");
        let badge = line.spans.iter().find(|s| s.content.as_ref() == " 已卡住 ").expect("徽章");
        assert_eq!(badge.style.bg, Some(Color::Rgb(51, 25, 25)), "和通知面板同一个 20% 暗底");
        assert_eq!(badge.style.fg, Some(Color::Rgb(232, 112, 112)));
        let rounds = line.spans.iter().find(|s| s.content.contains("184/256")).expect("轮次");
        assert_eq!(rounds.style.fg, Some(p.dim), "轮次压灰");
        // 选中行：普通文字走 accent 底＋ink 字；带自己底色的段（徽章）保留原样式，
        // 不然徽章底被高亮底盖掉、状态词就和背景融为一体了。
        let sel = row_line(&c, true, 4, 2, 80, &ui);
        let sel_badge = sel.spans.iter().find(|s| s.content.as_ref() == " 已卡住 ").expect("选中行的徽章");
        assert_eq!(sel_badge.style.bg, Some(Color::Rgb(51, 25, 25)), "徽章保留自己的 20% 暗底");
        assert_eq!(sel_badge.style.fg, Some(Color::Rgb(232, 112, 112)), "徽章字色不变");
        assert!(sel.spans.iter().filter(|s| s.style.bg != Some(Color::Rgb(51, 25, 25)))
                    .all(|s| s.style.bg == Some(p.accent)), "其余段仍是选中行的 accent 底");
        assert!(sel.spans.iter().filter(|s| !s.content.trim().is_empty() && s.style.bg == Some(p.accent))
                    .all(|s| s.style.fg == Some(p.ink)), "其余文字统一 ink");
    }

    #[test]
    fn draw_leaves_one_blank_row_above_the_list() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        ui.hosts = Some(Vec::new());
        ui.input = "/".into();
        ui.refresh_candidates();
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| draw(frame, frame.area(), &ui)).unwrap();
        let buf = terminal.backend().buffer();
        let row = |y: u16| (0..60).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(0).trim_end(), "", "第一行留空");
        assert!(row(1).contains("/clear"), "第二行起才是候选：{:?}", row(1));
    }

    #[test]
    fn model_stage_takes_the_second_segment_only() {
        assert!(model_stage("/model "), "刚敲完命令和空格");
        assert!(model_stage("/model deep"), "正在敲参数");
        assert!(!model_stage("/model"), "还没敲空格：还是命令候选");
        assert!(!model_stage("/model a b"), "第三段不归它");
        assert!(!model_stage("/land "), "别的命令的第二段不抢");
    }

    #[test]
    fn model_candidates_match_id_or_display_name() {
        let models: Vec<crate::models::ModelOption> = [
            ("qwenwork-enterprise/deepseek-v4-pro", "DeepSeek V4 Pro"),
            ("copilot/gpt-5.3-codex", "GPT-5.3 Codex"),
        ].iter().map(|(id, name)| crate::models::ModelOption { id: id.to_string(), name: name.to_string() }).collect();
        let all = model_candidates("/model ", &models);
        assert_eq!(all.len(), 2, "空参数列全量：{all:?}");
        assert_eq!(all[0].detail, "DeepSeek V4 Pro", "说明给名字");
        assert_eq!(all[0].insert, "/model qwenwork-enterprise/deepseek-v4-pro", "补全整段，无尾空格");
        let by_suffix = model_candidates("/model deepseek", &models);
        assert_eq!(by_suffix.len(), 1, "后缀命中：{by_suffix:?}");
        assert_eq!(model_candidates("/model CODEX", &models).len(), 1, "不分大小写");
    }

    #[test]
    fn descriptions_stay_short_enough_for_the_candidate_column() {
        // 60 列终端下：2 列提示符 + 28 列名字列 + 4 列空 → 说明只剩 26 列，超了就会被截成「…」。
        for c in slash_commands() {
            let w = UnicodeWidthStr::width(c.desc.as_str());
            assert!(w <= 26, "`{}` 的描述 {w} 列，60 列终端下会截断：{}", c.cmd, c.desc);
        }
    }

    #[test]
    fn label_column_comes_from_the_whole_list_not_the_filtered_one() {
        assert_eq!(slash_commands().len(), 11, "只认「斜杠命令」列表里的 11 条；下面「细节」小节不进候选");
        assert!(slash_commands().iter().all(|c| !c.desc.is_empty()), "每条命令都得有一句描述");
        assert_eq!(cmd_label_col(), slash_commands().iter().map(SlashCmd::label_width).max().unwrap());
        assert!(cmd_label_col() >= UnicodeWidthStr::width("/land <host> [--port <端口>]"), "最长的就是 /land 那条");
    }
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    fn write_list(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rumi-mentions-{tag}-{}.json", std::process::id()));
        std::fs::write(&p, r#"{"updated_at":"2027-01-01T13:44:00+08:00","stale_after_min":5.0,"agents":[
            {"agent_id":"Mac:dsh","host_type":"desktop","effective_status":"online","stale":false,"heartbeat_age_min":2.4,"capabilities":["any","aide"]},
            {"agent_id":"srv:b","host_type":"server","effective_status":"offline","stale":true,"heartbeat_age_min":40.0,"capabilities":["any"]}
        ]}"#).unwrap();
        p
    }

    #[test]
    fn at_stage_only_when_a_token_starts_with_at_and_has_no_space() {
        assert_eq!(at_stage("@"), Some((String::new(), String::new())));
        assert_eq!(at_stage("@ds"), Some((String::new(), "ds".into())));
        assert_eq!(at_stage("你好 @Mac:dsh"), Some(("你好 ".into(), "Mac:dsh".into())), "前面有字也行，前缀原样保留");
        assert!(at_stage("@dsh 说一下").is_none(), "@ 那段已经打完了（有空格）就不该再浮");
        assert!(at_stage("hello").is_none());
        assert!(at_stage("/land").is_none());
    }

    #[test]
    fn mention_candidates_list_online_first_and_mark_the_stale_ones() {
        let p = write_list("main");
        let cs = mention_candidates_from("@d", &p);
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!(cs[0].label, "@Mac:dsh");
        assert!(cs[0].detail.starts_with("desktop · online · 心跳 2 分钟前 · any,aide"), "{:?}", cs[0].detail);
        assert_eq!(cs[0].insert, "@Mac:dsh ", "补全整段带尾空格，接着打字");
        // @ 空 → 两个都列：在线的排前面，心跳旧/离线的照列但不许藏（01-01 用户定：在线的 dsh 不能因为没刷心跳就消失）
        let all = mention_candidates_from("@", &p);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0].label, "@Mac:dsh", "在线的排前面");
        assert_eq!(all[1].label, "@srv:b", "心跳旧的也列出来");
        assert!(all[1].detail.contains("offline（心跳旧）"), "状态写清楚：{:?}", all[1].detail);
        let with_prefix = mention_candidates_from("这个给 @srv", &p);
        assert_eq!(with_prefix.len(), 1, "{with_prefix:?}");
        assert_eq!(with_prefix[0].insert, "这个给 @srv:b ", "前缀原样保留");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn mention_candidates_are_empty_when_file_is_missing_or_broken() {
        assert!(mention_candidates_from("@x", std::path::Path::new("/nonexistent/agents.json")).is_empty());
        let p = std::env::temp_dir().join(format!("rumi-mentions-bad-{}.json", std::process::id()));
        std::fs::write(&p, "{not json").unwrap();
        assert!(mention_candidates_from("@x", &p).is_empty(), "坏文件不该炸");
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod goal_tests {
    use super::*;

    fn write_goals(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rumi-goals-{tag}-{}.json", std::process::id()));
        std::fs::write(&p, r#"{"updated_at":"2027-01-02T12:00:00+08:00","goals":[
            {"id":10,"phase":"blocked","title":"工具出口每日体检","rounds":5,"max_rounds":256},
            {"id":1,"phase":"active","title":"自助餐 2.16.2 交付","rounds":184,"max_rounds":256},
            {"id":7,"phase":"active","title":"笔记、执行器文档与术语库的持续锤炼","rounds":12,"max_rounds":256}
        ]}"#).unwrap();
        p
    }

    #[test]
    fn hash_stage_only_when_a_token_starts_with_hash_and_digits() {
        assert_eq!(hash_stage("#"), Some((String::new(), String::new())));
        assert_eq!(hash_stage("#9"), Some((String::new(), "9".into())));
        assert_eq!(hash_stage("看看 #1"), Some(("看看 ".into(), "1".into())), "前面有字也行");
        assert_eq!(hash_stage("按#1"), Some(("按".into(), "1".into())), "中文不带空格：文字后面直接跟 # 也要浮");
        assert_eq!(hash_stage("按#"), Some(("按".into(), String::new())), "刚打 # 就浮全量");
        assert_eq!(hash_stage("1#"), Some((String::new(), "1".into())), "1# 也认（数字在前 # 在后）");
        assert_eq!(hash_stage("把12#"), Some(("把".into(), "12".into())), "中文贴着 1# 也认");
        assert_eq!(hash_stage("把#1"), Some(("把".into(), "1".into())), "把#1 也认");
        assert_eq!(hash_stage("#"), Some((String::new(), String::new())));
        assert_eq!(hash_stage("把#7和#1"), Some(("把#7和".into(), "1".into())), "认当前 token 里最后一个 #");
        assert!(hash_stage("#9 那个").is_none(), "打完有空格的就不浮");
        assert!(hash_stage("#1a").is_none(), "# 后面只认数字");
        assert!(hash_stage("# 标题").is_none(), "markdown 的井号加空格不算");
        assert!(hash_stage("hello").is_none());
    }

    #[test]
    fn goal_candidates_list_id_state_and_title_sorted_by_id() {
        let p = write_goals("main");
        let all = goal_candidates_from("#", &p);
        let labels: Vec<&str> = all.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["#1", "#7", "#10"], "按编号升序");
        assert_eq!(all[0].detail, "{{进行中}} 自助餐 2.16.2 交付  %%(184/256 轮)%%",
                   "说明走模板记号（徽章＋压灰轮次），与右侧通知面板同一套写法");
        assert!(all[2].detail.starts_with("{{已卡住}} 工具出口每日体检"), "卡住的也列、状态用三字词：{}", all[2].detail);
        assert_eq!(all[0].insert, "#1 ", "补成 #编号 加尾空格");
        let one = goal_candidates_from("看看 #1", &p);
        assert_eq!(one.len(), 2, "#1 前缀命中 1、10：{one:?}");
        let typed = goal_candidates_from("#9", &p);
        assert!(typed.is_empty(), "没这个编号就没有候选");
        let with_prefix = goal_candidates_from("问下 #7", &p);
        assert_eq!(with_prefix[0].insert, "问下 #7 ", "前缀原样保留");
        let attached = goal_candidates_from("按#1", &p);
        assert_eq!(attached[0].insert, "按#1 ", "紧贴文字也补回原处，不加空格隔开");
        let reversed = goal_candidates_from("1#", &p);
        assert_eq!(reversed.len(), 2, "1# 命中 1、10：{reversed:?}");
        assert_eq!(reversed[0].insert, "#1 ", "1# 补成标准 #1");
        let reversed_prefix = goal_candidates_from("把7#", &p);
        assert_eq!(reversed_prefix[0].insert, "把#7 ", "前缀保留");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn goal_candidates_are_empty_when_file_is_missing_or_broken() {
        assert!(goal_candidates_from("#", std::path::Path::new("/nonexistent/goals.json")).is_empty());
        let p = std::env::temp_dir().join(format!("rumi-goals-bad-{}.json", std::process::id()));
        std::fs::write(&p, "{not json").unwrap();
        assert!(goal_candidates_from("#", &p).is_empty(), "坏文件不该炸");
        let _ = std::fs::remove_file(&p);
    }
}
