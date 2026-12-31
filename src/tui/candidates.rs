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
/// 名字列与说明之间固定空几列（对齐后统一走它）。
const CAND_GAP: usize = 4;
/// 名字列再宽也要给说明留这么多列（窄屏时宁可截名字，不把说明挤没）。
const MIN_DETAIL_COLS: usize = 18;

/// 命令候选的名字列宽：按**整份命令清单**里最长的标签算，不随过滤变（打字时列不跳）。
fn cmd_label_col() -> usize { slash_commands().iter().map(SlashCmd::label_width).max().unwrap_or(0) }

/// 一条候选行：名字补到 `col` 列、隔 `CAND_GAP` 列后接说明（高亮那行整行 accent 底，不放下的就截断）。
fn row_line(c: &Candidate, sel: bool, col: usize, indent: usize, width: usize, p: &crate::theme::Palette) -> Line<'static> {
    let bg = |s: Style| if sel { s.bg(p.accent) } else { s };
    let (label_fg, detail_fg) = if sel { (p.ink, p.ink) } else { (p.body, p.dim) };
    let label = fit(&c.label, col);
    let label_w = UnicodeWidthStr::width(label.as_str());
    let detail_x = indent + col + CAND_GAP;
    let detail = if c.detail.is_empty() || detail_x >= width { String::new() } else { fit(&c.detail, width - detail_x) };
    let mut spans = vec![
        Span::styled(" ".repeat(indent), bg(Style::default())),
        Span::styled(label, bg(Style::default().fg(label_fg).add_modifier(Modifier::BOLD))),
        Span::styled(" ".repeat(col.saturating_sub(label_w) + CAND_GAP), bg(Style::default())),
    ];
    let mut used = detail_x;
    if !detail.is_empty() {
        used += UnicodeWidthStr::width(detail.as_str());
        spans.push(Span::styled(detail, bg(Style::default().fg(detail_fg))));
    }
    if sel && used < width { spans.push(Span::styled(" ".repeat(width - used), bg(Style::default()))); }
    Line::from(spans)
}

/// 候选列表：贴在输入框上边框之上、跟输入文字左对齐，最多 `CAND_MAX` 行；
/// 名字列固定宽度（`UiState::cand_col`，按整份来源清单算，不随过滤变），说明从同一列起。
pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &UiState) {
    if ui.candidates.is_empty() || area.height == 0 { return; }
    let p = ui.palette;
    let width = area.width as usize;
    let indent = UnicodeWidthStr::width(PROMPT).min(width);
    let col = ui.cand_col.min(width.saturating_sub(indent + CAND_GAP + MIN_DETAIL_COLS));
    let start = ui.cand_idx.saturating_sub(CAND_MAX - 1).min(ui.candidates.len().saturating_sub(CAND_MAX));
    // 头一行留空（`view::draw` 给的区高度 = 列表行数 + 1），候选从第二行起。
    let mut rows = vec![Line::default()];
    rows.extend(ui.candidates.iter().enumerate().skip(start).take(CAND_MAX).map(|(i, c)| row_line(c, i == ui.cand_idx, col, indent, width, &p)));
    frame.render_widget(Paragraph::new(rows), area);
}


impl UiState {
    /// 重算候选：输入变了就把高亮归零、解掉 Esc 的收起（打字又把它叫回来）；
    /// host 清单只读一次 ssh 配置，纯内存过滤，不碰磁盘。
    pub(super) fn refresh_candidates(&mut self) {
        if self.cand_input != self.input { self.cand_input = self.input.clone(); self.cand_hidden = false; self.cand_idx = 0; }
        let (cands, col) = if self.cand_hidden {
            (Vec::new(), self.cand_col)
        } else if host_stage(&self.input) {
            let hosts = self.hosts.get_or_insert_with(crate::session::land_hosts);
            (host_candidates(&self.input, hosts), hosts.iter().map(|h| UnicodeWidthStr::width(h.alias.as_str())).max().unwrap_or(0))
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
        let short = Candidate { label: "/clear".into(), detail: "清空对话".into(), insert: "/clear ".into() };
        let long = Candidate { label: "/land <host> [--port <端口>]".into(), detail: "落下对端".into(), insert: "/land ".into() };
        let text = |l: &Line| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        let at = |s: &str, pat: &str| UnicodeWidthStr::width(&s[..s.find(pat).unwrap()]);
        let col = UnicodeWidthStr::width(long.label.as_str());
        let a = text(&row_line(&short, false, col, 2, 90, &p));
        let b = text(&row_line(&long, false, col, 2, 90, &p));
        assert_eq!(at(&a, "清空对话"), 2 + col + CAND_GAP, "短名字补空格，说明落到固定列");
        assert_eq!(at(&b, "落下对端"), 2 + col + CAND_GAP, "长名字占满列宽，说明也落到同一列");
        let sel = row_line(&short, true, col, 2, 90, &p);
        assert!(sel.spans.iter().all(|s| s.style.bg == Some(p.accent)), "选中行连补的空格也带 accent 底");
        assert_eq!(UnicodeWidthStr::width(text(&sel).as_str()), 90, "选中行补满整行");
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
    fn descriptions_stay_short_enough_for_the_candidate_column() {
        // 60 列终端下：2 列提示符 + 28 列名字列 + 4 列空 → 说明只剩 26 列，超了就会被截成「…」。
        for c in slash_commands() {
            let w = UnicodeWidthStr::width(c.desc.as_str());
            assert!(w <= 26, "`{}` 的描述 {w} 列，60 列终端下会截断：{}", c.cmd, c.desc);
        }
    }

    #[test]
    fn label_column_comes_from_the_whole_list_not_the_filtered_one() {
        assert_eq!(slash_commands().len(), 9, "只认「斜杠命令」列表里的 9 条；下面「细节」小节不进候选");
        assert!(slash_commands().iter().all(|c| !c.desc.is_empty()), "每条命令都得有一句描述");
        assert_eq!(cmd_label_col(), slash_commands().iter().map(SlashCmd::label_width).max().unwrap());
        assert!(cmd_label_col() >= UnicodeWidthStr::width("/land <host> [--port <端口>]"), "最长的就是 /land 那条");
    }
}
