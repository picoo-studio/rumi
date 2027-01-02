//! 鼠标选中对话记录并复制：拖选、双击选词、三击整行，松开左键即写入剪贴板（终端选中复制的口径）。

use std::time::{Duration, Instant};

use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::theme::Palette;

use super::app::UiState;
use super::clipboard;

pub(super) fn clear(ui: &mut UiState) -> bool {
    ui.select.clear() | ui.panel_select.clear()
}

/// 一次鼠标事件该干什么：拖选/双击/三击选完把文字交出去，单击交回给调用方（点链接）。
/// 落在打开的右侧详情面板里就走 `panel_select`，否则走左侧对话流 `select`。
pub(super) fn down(col: u16, row: u16, ui: &mut UiState) {
    let text = if ui.panel.is_open() && ui.panel_select.contains(col, row) {
        ui.select.clear();
        ui.panel_select.down(col, row)
    } else {
        ui.panel_select.clear();
        ui.select.down(col, row)
    };
    if let Some(text) = text { write(ui, &text); }
}

pub(super) fn drag(col: u16, row: u16, ui: &mut UiState) {
    if ui.panel_select.is_dragging() { ui.panel_select.drag(col, row); }
    else { ui.select.drag(col, row); }
}

/// 返回 true 表示单击（没拖过），调用方按点击链接处理。
pub(super) fn up(col: u16, row: u16, ui: &mut UiState) -> bool {
    let (text, click) = if ui.panel_select.is_dragging() || (ui.panel.is_open() && ui.panel_select.contains(col, row)) {
        ui.panel_select.up(col, row)
    } else {
        ui.select.up(col, row)
    };
    if let Some(text) = text { write(ui, &text); }
    click
}

fn write(ui: &mut UiState, text: &str) {
    let text = text.trim_end();
    if text.is_empty() { return; }
    if let Err(err) = clipboard::write(text) {
        ui.push_error(err);
    }
}

/// 连击判定窗口：两次按下间隔小于它且落在同一格（列差 ≤1、同行）才算双击/三击。
const CLICK_GAP: Duration = Duration::from_millis(450);

/// 一屏可见行的原文、右对齐偏移与「是否上一行的折行延续」（复制时延续行接上不换行）。
struct Row { text: String, shift: u16, wrapped: bool }

/// 选区端点：视口内行号 + 显示列（均相对对话区左上角）。
type Pos = (usize, u16);

#[derive(Default)]
pub(super) struct State {
    rect: Rect,
    rows: Vec<Row>,
    anchor: Option<Pos>,
    head: Option<Pos>,
    dragging: bool,
    clicks: usize,
    last_click: Option<(Instant, Pos)>,
}

impl State {
    pub(super) fn contains(&self, col: u16, row: u16) -> bool { self.rel(col, row).is_some() }
    pub(super) fn is_dragging(&self) -> bool { self.dragging }

    /// 清掉选区；返回之前有没有选区（用来判断要不要重画）。
    pub(super) fn clear(&mut self) -> bool {
        let had = self.anchor.is_some();
        self.anchor = None;
        self.head = None;
        self.dragging = false;
        had
    }

    /// 每帧记下对话区与可见行：选中映射与复制都基于屏上看到的样子。生成中（行会移位）清掉选区。
    pub(super) fn observe(&mut self, rect: Rect, lines: &[Line<'static>], wrapped: &[bool], busy: bool) {
        self.rect = rect;
        self.rows = lines.iter().enumerate().map(|(i, line)| Row {
            text: line.spans.iter().map(|s| s.content.as_ref()).collect(),
            shift: match line.alignment {
                Some(Alignment::Right) => rect.width.saturating_sub(line.width() as u16),
                Some(Alignment::Center) => rect.width.saturating_sub(line.width() as u16) / 2,
                _ => 0,
            },
            wrapped: wrapped.get(i).copied().unwrap_or(false),
        }).collect();
        if busy { self.clear(); }
    }

    /// 按下左键：连击判定后要么定个起点（等着拖），要么直接选中词/整行。返回要复制的文字。
    fn down(&mut self, col: u16, row: u16) -> Option<String> {
        let pos = self.rel(col, row);
        self.clicks = match (self.last_click, pos) {
            (Some((t, p)), Some(q)) if t.elapsed() < CLICK_GAP && p.0 == q.0 && p.1.abs_diff(q.1) <= 1 => self.clicks + 1,
            _ => 1,
        };
        self.last_click = pos.map(|p| (Instant::now(), p));
        self.dragging = false;
        let Some(pos) = pos else { self.clear(); return None; };
        match self.clicks {
            1 => { self.anchor = Some(pos); self.head = Some(pos); self.dragging = true; None }
            2 => { self.select_word(pos); self.selected_text() }
            _ => { self.select_line(pos); self.selected_text() }
        }
    }

    fn drag(&mut self, col: u16, row: u16) {
        if !self.dragging || self.rows.is_empty() { return; }
        let x = col.saturating_sub(self.rect.x).min(self.rect.width.saturating_sub(1));
        let last = self.rows.len() - 1;
        self.head = Some((usize::from(row.saturating_sub(self.rect.y)).min(last), x));
    }

    /// 松开左键：返回 `(拖选出来的文字, 是否单击)`。
    fn up(&mut self, _col: u16, _row: u16) -> (Option<String>, bool) {
        let dragged = self.dragging && self.anchor != self.head;
        self.dragging = false;
        if dragged { return (self.selected_text(), false); }
        if self.clicks <= 1 { self.clear(); return (None, true); }
        (None, false)
    }

    /// 把选区那几段换成高亮底色（按显示列拆 span；选区端点落在字符边界上）。
    pub(super) fn paint(&self, lines: &mut [Line<'static>], palette: &Palette) {
        let (Some(a), Some(h)) = (self.anchor, self.head) else { return };
        let (lo, hi) = order(a, h);
        let style = Style::default().bg(palette.accent).fg(palette.ink);
        for r in lo.0..=hi.0.min(self.rows.len().saturating_sub(1)) {
            let Some(row) = self.rows.get(r) else { continue };
            let Some(line) = lines.get_mut(r) else { continue };
            let chars: Vec<char> = row.text.chars().collect();
            let (s, e) = char_range(row, &chars, r, lo, hi);
            if e > s { restyle(line, row.shift, cell_of(row, &chars, s), cell_of(row, &chars, e), style); }
        }
    }

    fn rel(&self, col: u16, row: u16) -> Option<Pos> {
        let rect = self.rect;
        if col < rect.x || col >= rect.x + rect.width || row < rect.y || row >= rect.y + rect.height { return None; }
        let r = usize::from(row - rect.y);
        (r < self.rows.len()).then(|| (r, col - rect.x))
    }

    /// 双击选中词：连续的字母数字/下划线（中文连排按同一规则整段选中），标点只选它自己。
    fn select_word(&mut self, pos: Pos) {
        let Some(row) = self.rows.get(pos.0) else { return };
        let chars: Vec<char> = row.text.chars().collect();
        if chars.is_empty() { self.clear(); return; }
        let i = char_at(row, &chars, pos.1).min(chars.len() - 1);
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let (mut s, mut e) = (i, i + 1);
        if word(chars[i]) {
            while s > 0 && word(chars[s - 1]) { s -= 1; }
            while e < chars.len() && word(chars[e]) { e += 1; }
        }
        self.anchor = Some((pos.0, cell_of(row, &chars, s)));
        self.head = Some((pos.0, cell_of(row, &chars, e - 1)));
    }

    /// 三击选中整行（含它的折行延续）。
    fn select_line(&mut self, pos: Pos) {
        let (mut r0, mut r1) = (pos.0, pos.0);
        while r0 > 0 && self.rows[r0].wrapped { r0 -= 1; }
        while r1 + 1 < self.rows.len() && self.rows[r1 + 1].wrapped { r1 += 1; }
        self.anchor = Some((r0, 0));
        self.head = Some((r1, u16::MAX));
    }

    pub(super) fn selected_text(&self) -> Option<String> {
        let (Some(a), Some(h)) = (self.anchor, self.head) else { return None };
        let (lo, hi) = order(a, h);
        let mut out = String::new();
        for r in lo.0..=hi.0.min(self.rows.len().saturating_sub(1)) {
            let row = &self.rows[r];
            let chars: Vec<char> = row.text.chars().collect();
            let (s, e) = char_range(row, &chars, r, lo, hi);
            let seg: String = chars[s..e].iter().collect();
            if r == lo.0 { out.push_str(&seg); }
            else if row.wrapped { out.push_str(seg.trim_start()); }
            else { out.push('\n'); out.push_str(&seg); }
        }
        Some(out.trim_end().to_string())
    }
}

fn order(a: Pos, h: Pos) -> (Pos, Pos) { if a <= h { (a, h) } else { (h, a) } }

/// 该行被选中的字符下标区间 `[start, end)`；端点行按列定位，中间行整行。
fn char_range(row: &Row, chars: &[char], r: usize, lo: Pos, hi: Pos) -> (usize, usize) {
    if chars.is_empty() { return (0, 0); }
    let start = if r == lo.0 { char_at(row, chars, lo.1).min(chars.len() - 1) } else { 0 };
    let end = if r == hi.0 { (char_at(row, chars, hi.1) + 1).min(chars.len()) } else { chars.len() };
    (start.min(end), end)
}

/// 显示列 → 该列上的字符下标（越过行尾给字符数）。
fn char_at(row: &Row, chars: &[char], col: u16) -> usize {
    let mut x = row.shift;
    for (i, ch) in chars.iter().enumerate() {
        let w = UnicodeWidthChar::width(*ch).unwrap_or(0).max(1) as u16;
        if col < x + w { return i; }
        x += w;
    }
    chars.len()
}

/// 字符下标 → 它左边界所在的显示列（行首字符的列要算上右对齐偏移）。
fn cell_of(row: &Row, chars: &[char], idx: usize) -> u16 {
    let mut x = row.shift;
    for ch in &chars[..idx.min(chars.len())] { x += UnicodeWidthChar::width(*ch).unwrap_or(0).max(1) as u16; }
    x
}

/// 把显示列区间 `[from, to)` 的字符换成选中样式，其余原样保留（按需拆 span）。`shift` 是该行的右对齐偏移。
fn restyle(line: &mut Line<'static>, shift: u16, from: u16, to: u16, style: Style) {
    let mut out: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 2);
    let mut col = shift;
    for span in line.spans.drain(..) {
        let (mut run, mut run_style) = (String::new(), None);
        for ch in span.content.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1) as u16;
            let st = if col >= from && col < to { style } else { span.style };
            if run_style != Some(st) {
                if let Some(prev) = run_style { out.push(Span::styled(std::mem::take(&mut run), prev)); }
                run_style = Some(st);
            }
            run.push(ch);
            col += w;
        }
        if let Some(prev) = run_style { out.push(Span::styled(run, prev)); }
    }
    line.spans = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> (Vec<Line<'static>>, Vec<bool>) {
        let l = |t: &str| Line::from(Span::raw(t.to_string()));
        (vec![l("已复制 13 字，abc_def"), l("第二行"), l("  wrapped")], vec![false, false, true])
    }

    fn state() -> State {
        let (l, w) = lines();
        let mut s = State::default();
        s.observe(Rect::new(2, 1, 30, 3), &l, &w, false);
        s
    }

    #[test]
    fn drag_selection_maps_cells_to_chars_and_joins_wrapped_rows() {
        let mut s = state();
        s.anchor = Some((0, 0));
        s.head = Some((0, 5));
        assert_eq!(s.selected_text().unwrap(), "已复制");
        // 拖过第 2、3 行：第 3 行是折行延续，接上不换行、去掉悬挂缩进。
        s.anchor = Some((0, 0));
        s.head = Some((2, 2));
        assert_eq!(s.selected_text().unwrap(), "已复制 13 字，abc_def\n第二行w");
    }

    #[test]
    fn double_click_selects_word_or_single_punctuation() {
        let mut s = state();
        s.select_word((0, 15)); // 落在 abc_def 里
        assert_eq!(s.selected_text().unwrap(), "abc_def");
        s.select_word((0, 0)); // 中文连排直到标点/空格
        assert_eq!(s.selected_text().unwrap(), "已复制");
        s.select_word((0, 7)); // 空格后的数字
        assert_eq!(s.selected_text().unwrap(), "13");
        s.select_word((0, 12)); // 中文逗号只选它自己
        assert_eq!(s.selected_text().unwrap(), "，");
    }

    #[test]
    fn triple_click_takes_the_whole_wrapped_line() {
        let mut s = state();
        s.select_line((1, 0));
        assert_eq!(s.selected_text().unwrap(), "第二行wrapped");
    }

    #[test]
    fn drag_paints_only_the_selected_cells() {
        use ratatui::{backend::TestBackend, Terminal};
        use super::super::app::Entry;

        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.entries.push(Entry::Assistant { text: "hello world".into() });
        let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
        terminal.draw(|f| super::super::view::draw(f, &mut ui)).unwrap();
        // 正文那一行（`  hello world`）在哪由尾部空行数决定，不写死行号；列 2..=6 是 hello。
        let y = (0..8u16)
            .find(|&y| (0..30u16).any(|x| terminal.backend().buffer()[(x, y)].symbol() == "h"))
            .expect("屏幕上找不到正文那一行");
        super::down(2, y, &mut ui);
        super::drag(6, y, &mut ui);
        terminal.draw(|f| super::super::view::draw(f, &mut ui)).unwrap();
        let accent = ui.palette.accent;
        let bg: Vec<_> = (0..10).map(|x| terminal.backend().buffer()[(x, y)].bg).collect();
        assert!(bg[2..7].iter().all(|&c| c == accent), "{bg:?}");
        assert!(bg[..2].iter().chain(&bg[7..]).all(|&c| c != accent), "{bg:?}");
    }
}
