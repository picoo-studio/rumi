//! 输入框上方的候选：一个机制两种来源——第一段是斜杠命令（从内嵌 README「用法速览」抽，与 `/help` 同源），
//! `/land` 的第二段是 host（`session::land_hosts()`，跟 `rumi land` 空参、`/land` 空参同一份清单）。

use std::sync::OnceLock;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::app::UiState;
use super::paint::{PROMPT, fit};

/// 输入框浮着的一条候选：`label` 是名（命令带用法尾巴），`detail` 是说明，`insert` 是选定后整段填回的输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate { pub(super) label: String, pub(super) detail: String, pub(super) insert: String }

/// 一条斜杠命令：命令名、用法尾巴、说明。
struct SlashCmd { cmd: String, usage: String, desc: String }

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
    slash_commands().iter().filter(|c| c.cmd.starts_with(input)).map(|c| Candidate {
        label: if c.usage.is_empty() { c.cmd.clone() } else { format!("{} {}", c.cmd, c.usage) },
        detail: c.desc.clone(),
        insert: format!("{} ", c.cmd),
    }).collect()
}

/// 是不是在 `/land` 的第二段（那一段的候选是 host 而不是命令）。
fn host_stage(input: &str) -> bool {
    let toks: Vec<&str> = input.split_whitespace().collect();
    match toks.len() {
        1 => toks[0] == "/land" && input.ends_with(' '),
        2 => toks[0] == "/land" && !input.ends_with(' '),
        _ => false,
    }
}

/// `/land` 第二段的候选：别名 + 地址；补全不加尾空格，方便接着敲 `--port`。
fn host_candidates(input: &str, hosts: &[crate::session::LandHost]) -> Vec<Candidate> {
    let prefix = input.split_whitespace().nth(1).unwrap_or("");
    hosts.iter().filter(|h| h.alias.starts_with(prefix)).map(|h| Candidate { label: h.alias.clone(), detail: h.detail(), insert: format!("/land {}", h.alias) }).collect()
}

/// 输入框上方的候选最多显示几行（多了在列表里滚，高亮那条一直在可视区）。
pub(super) const CAND_MAX: usize = 6;

/// 候选列表：贴在输入框上边框之上、跟输入文字左对齐，最多 `CAND_MAX` 行；
/// 高亮那行整行 accent 底（名字粗体），说明放不下就截断。
pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &UiState) {
    if ui.candidates.is_empty() || area.height == 0 { return; }
    let p = ui.palette;
    let width = area.width as usize;
    let indent = UnicodeWidthStr::width(PROMPT).min(width);
    let start = ui.cand_idx.saturating_sub(CAND_MAX - 1).min(ui.candidates.len().saturating_sub(CAND_MAX));
    let rows: Vec<Line<'static>> = ui.candidates.iter().enumerate().skip(start).take(CAND_MAX).map(|(i, c)| {
        let sel = i == ui.cand_idx;
        let bg = |s: Style| if sel { s.bg(p.accent) } else { s };
        let (label_fg, detail_fg) = if sel { (p.ink, p.ink) } else { (p.body, p.dim) };
        let label_w = UnicodeWidthStr::width(c.label.as_str());
        let room = width.saturating_sub(indent + label_w + 2);
        let detail = if c.detail.is_empty() || room == 0 { String::new() } else { fit(&c.detail, room) };
        let mut spans = vec![
            Span::styled(" ".repeat(indent), bg(Style::default())),
            Span::styled(c.label.clone(), bg(Style::default().fg(label_fg).add_modifier(Modifier::BOLD))),
        ];
        let mut used = indent + label_w;
        if !detail.is_empty() {
            used += 2 + UnicodeWidthStr::width(detail.as_str());
            spans.push(Span::styled("  ", bg(Style::default())));
            spans.push(Span::styled(detail, bg(Style::default().fg(detail_fg))));
        }
        if sel && used < width { spans.push(Span::styled(" ".repeat(width - used), bg(Style::default()))); }
        Line::from(spans)
    }).collect();
    frame.render_widget(Paragraph::new(rows), area);
}


impl UiState {
    /// 重算候选：输入变了就把高亮归零、解掉 Esc 的收起（打字又把它叫回来）；
    /// host 清单只读一次 ssh 配置，纯内存过滤，不碰磁盘。
    pub(super) fn refresh_candidates(&mut self) {
        if self.cand_input != self.input { self.cand_input = self.input.clone(); self.cand_hidden = false; self.cand_idx = 0; }
        self.candidates = if self.cand_hidden {
            Vec::new()
        } else if host_stage(&self.input) {
            let hosts = self.hosts.get_or_insert_with(crate::session::land_hosts);
            host_candidates(&self.input, hosts)
        } else {
            cmd_candidates(&self.input)
        };
        self.cand_idx = self.cand_idx.min(self.candidates.len().saturating_sub(1));
    }

    /// `Tab`/`Shift+Tab`：在候选里循环挑一条（不立即改输入）。
    pub(super) fn cand_step(&mut self, d: isize) {
        if self.candidates.is_empty() { return; }
        self.cand_idx = (self.cand_idx as isize + d).rem_euclid(self.candidates.len() as isize) as usize;
    }

    /// `Enter`：有候选且补全后的输入跟现在的不一样 → 补全（返回 true，不发送）；
    /// 已经相同（就是自己敲的那条）→ 返回 false，照旧发送（否则永远发不出去）。
    pub(super) fn accept_candidate(&mut self) -> bool {
        let Some(c) = self.candidates.get(self.cand_idx) else { return false };
        if c.insert == self.input { return false; }
        self.input = c.insert.clone();
        self.cursor = self.input.len();
        true
    }

    /// `Esc`：候选开着就只收候选（返回 true），别的事不动。
    pub(super) fn dismiss_candidates(&mut self) -> bool {
        if self.candidates.is_empty() { return false; }
        self.cand_hidden = true;
        self.candidates.clear();
        true
    }
}
