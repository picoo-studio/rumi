//! 右侧详情面板：固定顶栏（徽章 + 标题 + 关闭 + 元信息 + 细分割线）+ 可滚动正文（可选左侧目录）。

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::links::{LinkSpan, RenderLine};
use super::markdown::{self, TocEntry};
use super::paint::{self, scrollbar_always};
use super::UiState;

pub(super) const MIN_TRANSCRIPT: u16 = 40;
pub(super) const PANEL_GAP: u16 = 2;
pub(super) const PANEL_MIN: u16 = 30;
// 开面板的最小总宽：对话区保底 + 空隙 + 面板最小宽，三者之和（64 时面板会被挤到 22 列）。
pub(super) const MIN_TOTAL_WIDTH: u16 = MIN_TRANSCRIPT + PANEL_GAP + PANEL_MIN;
const CHAT_PERCENT: u16 = 40;
const PAD_X: u16 = 2;
const PAD_TOP: u16 = 1;
const TEXT_RESERVE: u16 = PAD_X + 1;
const TOC_MIN: usize = 3;
const TOC_SIDEBAR_MIN_TEXT: usize = 66;
const TOC_GAP: usize = 3;
const TOC_COL_MIN: usize = 16;
const TOC_COL_MAX: usize = 22;
const READ_WIDTH_MAX: usize = 96;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Target { #[default] Closed, Doc(PathBuf), Notices, Jobs }

/// 顶栏右侧三个可点控件（命中区 `UiState.panel_hits`）：`‹` 后退、`›` 前进、`×` 关闭。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelBtn { Back, Forward, Close }

struct CachedDetail {
    target: Target, text_width: usize, fetched_at: Instant,
    view: DetailView, body_w: usize, toc_sidebar: bool, toc_w: usize, toc_take: usize,
    /// 上次建视图时读到的文件戳（mtime + 长度）；只有它变了才值得重新解析。
    stamp: Option<FileStamp>,
}

type FileStamp = (std::time::SystemTime, u64);

fn file_stamp(target: &Target) -> Option<FileStamp> {
    match target {
        Target::Doc(path) => {
            let md = fs::metadata(path).ok()?;
            Some((md.modified().ok()?, md.len()))
        }
        Target::Closed | Target::Notices | Target::Jobs => None,
    }
}

#[derive(Default)]
pub(super) struct PanelState {
    pub(super) target: Target, pub(super) scroll: usize,
    /// 打开面板那一刻 `ui.entries.len()`：只有 `< opened_at_entry` 的历史对话变骨架屏，之后的新对话不受影响。
    pub(super) opened_at_entry: Option<usize>,
    /// 后退/前进栈：面板里点另一篇 md 压栈，可原路退回（关闭面板即清空）。
    back: Vec<Target>, forward: Vec<Target>,
    scroll_memo: HashMap<Target, usize>, cache: Option<CachedDetail>,
    /// 面板开/关/切换目标时置 true，主循环下一帧做无闪全量重画（清宽字符残影）。
    pub(super) dirty_repaint: bool,
}

impl PanelState {
    pub(super) fn is_open(&self) -> bool { self.target != Target::Closed }
    /// 换到另一个目标（保留滚动位置记忆、丢缓存）；不动后退/前进栈。
    fn retarget(&mut self, target: Target) {
        if self.target != Target::Closed { self.scroll_memo.insert(self.target.clone(), self.scroll); }
        self.scroll = self.scroll_memo.get(&target).copied().unwrap_or(0);
        if self.target != target { self.dirty_repaint = true; }
        self.target = target; self.cache = None;
    }
    /// 打开／点链接跳到另一篇：面板本来开着就把当前这篇压进后退栈、清空前进栈。
    pub(super) fn switch(&mut self, target: Target) {
        if self.target == target { return; }
        if self.is_open() { self.back.push(self.target.clone()); self.forward.clear(); }
        self.retarget(target);
    }
    pub(super) fn can_back(&self) -> bool { !self.back.is_empty() }
    pub(super) fn can_forward(&self) -> bool { !self.forward.is_empty() }
    pub(super) fn back(&mut self) {
        let Some(prev) = self.back.pop() else { return };
        self.forward.push(self.target.clone());
        self.retarget(prev);
    }
    pub(super) fn forward(&mut self) {
        let Some(next) = self.forward.pop() else { return };
        self.back.push(self.target.clone());
        self.retarget(next);
    }
    pub(super) fn close(&mut self) {
        if self.target != Target::Closed { self.scroll_memo.insert(self.target.clone(), self.scroll); self.dirty_repaint = true; }
        self.target = Target::Closed; self.scroll = 0; self.cache = None;
        self.opened_at_entry = None;
        self.back.clear(); self.forward.clear();
    }
    /// 内容来源变了（新通知到）→ 丢掉缓存，下一帧重排。
    pub(super) fn invalidate(&mut self) { self.cache = None; }
}

pub(super) fn panel_width(total: u16) -> u16 {
    (total.saturating_mul(100 - CHAT_PERCENT) / 100)
        .max(PANEL_MIN)
        .min(total.saturating_sub(MIN_TRANSCRIPT + PANEL_GAP))
}

struct DetailView { kind_tag: String, title: String, summary: Option<Line<'static>>, body: Vec<RenderLine>, toc: Vec<TocEntry> }

fn toc_layout(has_toc: bool, text_width: usize) -> (bool, usize, usize, usize) {
    let sidebar = has_toc && text_width >= TOC_SIDEBAR_MIN_TEXT;
    let toc_w = if sidebar { (text_width / 4).clamp(TOC_COL_MIN, TOC_COL_MAX) } else { 0 };
    let toc_take = if sidebar { toc_w + TOC_GAP } else { 0 };
    let body_w = text_width.saturating_sub(toc_take).min(READ_WIDTH_MAX).max(1);
    (sidebar, toc_w, toc_take, body_w)
}

/// 状态徽章的固定列宽（列）：三字词正好 8 列，两字词两边各补一格对齐。
const STATUS_TAG_WIDTH: usize = 8;

/// 轮次段长什么样：`184/256`（可带 ` 轮`）——旧文案里夹在状态与标题中间的那段。
fn looks_like_rounds(s: &str) -> bool {
    let core = s.trim().strip_suffix(" 轮").unwrap_or(s.trim()).trim();
    let Some((a, b)) = core.split_once('/') else { return false };
    !a.is_empty() && !b.is_empty()
        && a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit())
}

/// 要点拆三段：`#1 卡住 · 对齐线重构` →（编号、状态、标题）；旧文案 `#1 卡住 · 184/256 轮 · 对齐线重构`
/// 中间那段轮次跳过（轮次现在只在详情 md 头部）。格式对不上（别家文案）就 None → 整句按原样排，不丢字。
fn split_head_parts(head: &str) -> Option<(String, String, String)> {
    let segs: Vec<&str> = head.split(" · ").collect();
    if segs.len() < 2 { return None; }
    let mut words = segs[0].split(' ');
    let id = words.next()?.trim();
    let status = words.next()?.trim();
    if !id.starts_with('#') || status.is_empty() { return None; }
    let rest = if segs.len() > 2 && looks_like_rounds(segs[1]) { &segs[2..] } else { &segs[1..] };
    let title = rest.join(" · ");
    if title.is_empty() { return None; }
    Some((id.to_string(), status.to_string(), title))
}

/// 通知清单正文：按来源分组（组头只写一次，带条数），组内一条一块——**主行＝`#N`（固定 4 列）＋状态徽章（固定 8 列）
/// ＋标题（白粗，主层级）**（徽章底＝同色系压到明度 20% 的暗底，字＝同色系原色，色系取 `online`／`accent`／`err`／`dim`，
/// 无色模式退化成加粗纯文字；徽章占位固定所以标题起点对齐）、说明（dim，折行全展示，不裁剪）、`详情 →` 单起一行——
/// 后两者都缩到标题列（`title_col` = 15），跟标题对齐而不是跟 `#N` 对齐；
/// 组间空 2 行，组内条目间空 1 行（亲密性：组内紧、组间松）。格式对不上的整句依旧当要点（body 粗体，缩进 2）。
/// 轮次不进列表（它在详情 md 头部），所以列表每条的元信息只剩一枚徽章。
/// 其余按四条审：对齐（主行／说明／详情都从标题列起排）、重复（每条同一结构）、
/// 对比（编号＋标题白粗／徽章底色／说明 dim／详情带下划线）。
/// 是给用户看的，不是给执行器看的：内部路径只进「详情」链接的目标，不上屏。
fn notices_body(ui: &UiState, width: usize) -> Vec<RenderLine> {
    let p = ui.palette;
    let dim = Style::default().fg(p.dim);
    if ui.notices.is_empty() { return vec![RenderLine::from(Line::styled("暂无。", dim))]; }
    let link = Style::default().fg(p.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let strong = Style::default().fg(p.body).add_modifier(Modifier::BOLD);
    let mut groups: Vec<(String, Vec<&crate::notify::Notice>)> = Vec::new();
    for n in &ui.notices {
        match groups.iter_mut().find(|(f, _)| *f == n.from) {
            Some((_, v)) => v.push(n),
            None => groups.push((n.from.clone(), vec![n])),
        }
    }
    for (_, v) in groups.iter_mut() { v.sort_by_key(|n| first_number(&n.text)); }
    let mut out = Vec::new();
    for (gi, (from, items)) in groups.iter().enumerate() {
        if gi > 0 {
            out.push(RenderLine::from(Line::default()));
            out.push(RenderLine::from(Line::default())); // 组间 2 行
        }
        out.push(RenderLine::linked(vec![
            LinkSpan::styled("▍ ", dim),
            LinkSpan::styled(from.clone(), strong),
            LinkSpan::styled(format!(" {}", items.len()), dim),
        ]));
        for (ii, n) in items.iter().enumerate() {
            if ii > 0 { out.push(RenderLine::from(Line::default())); } // 组内 1 行
            let flat = n.text.replace('\n', " ").trim().to_string();
            let (head, tail) = split_head(&flat);
            let w = width.max(1);
            // 标题列 = 2（条目缩进）＋4（`#N` 占位）＋8（徽章占位）＋1（隔一格）；说明与「详情」都对齐到这一列。
            let title_col = 2 + 4 + STATUS_TAG_WIDTH + 1;
            let mut content_col = 2;                  // 拆不出状态词（别家文案）就还是跟着要点缩进 2
            let parts = split_head_parts(&head).and_then(|(id, status, title)| {
                let tone = p.status_tone(&status)?;       // 认得出的状态词才拆列
                Some((id, status, title, tone))
            });
            match parts {
                Some((id, status, title, tone)) => {
                    // 单行：`#N`（固定 4 列）＋状态徽章（固定 8 列，同色系 20% 暗底＋同色系文本）＋标题（白粗，主层级）；
                    // 徽章占位固定，所以三个状态的标题起点都在同一列（折行也缩到标题列）。状态词一律三字（已卡住／已暂停）。
                    let title_st = Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD);
                    let gap = STATUS_TAG_WIDTH.saturating_sub(status.width());
                    let tag = format!("{}{}{}", " ".repeat(gap / 2), status, " ".repeat(gap - gap / 2));
                    let chip = Style::default().fg(p.literal(tone)).bg(p.literal(crate::theme::shade20(tone)))
                        .add_modifier(Modifier::BOLD);
                    out.extend(markdown::wrap_link_lines(vec![
                        LinkSpan::raw("  "),
                        LinkSpan::styled(format!("{id:<4}"), title_st),
                        LinkSpan::styled(tag, chip),
                        LinkSpan::raw(" "),
                        LinkSpan::styled(title, title_st),
                    ], w, title_col));
                    content_col = title_col;
                }
                None => out.extend(markdown::wrap_link_lines(vec![LinkSpan::raw("  "), LinkSpan::styled(head, strong)], w, 2)),
            }
            if !tail.is_empty() {
                out.extend(markdown::wrap_link_lines(vec![
                    LinkSpan::raw(" ".repeat(content_col)), LinkSpan::styled(tail, dim)], w, content_col));
            }
            if let Some(md) = n.md.as_deref().filter(|m| !m.is_empty()) {
                out.push(RenderLine::linked(vec![
                    LinkSpan::raw(" ".repeat(content_col)),
                    LinkSpan::styled("详情 →", link).web(Some(std::sync::Arc::from(md))),
                ]));
            }
        }
    }
    out
}

/// 首行要点与说明：按第一个全角冒号切（`goal 1 卡住：自动收敛…` → `goal 1 卡住` ／ `自动收敛…`）；没有冒号就整句是要点。
fn split_head(s: &str) -> (String, String) {
    match s.split_once('：') {
        Some((h, t)) => (h.trim().to_string(), t.trim().to_string()),
        None => (s.trim().to_string(), String::new()),
    }
}

/// 同来源内按正文里第一个数字排（`goal 7` 在 `goal 10` 前）；没有数字的排最后也稳。
fn first_number(s: &str) -> u32 {
    let d = s.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect::<String>();
    d.parse().unwrap_or(u32::MAX)
}


fn jobs_body(ui: &UiState, width: usize) -> Vec<RenderLine> {
    let p = ui.palette;
    let bold = Style::default().fg(p.body).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(p.dim);
    let accent = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
    if ui.job_items.is_empty() {
        return vec![RenderLine::from(Line::styled("暂无后台作业。", dim))];
    }
    let mut out = Vec::new();
    for (i, j) in ui.job_items.iter().enumerate() {
        if i > 0 { out.push(RenderLine::default()); }
        let st = if j.running { format!("running · {}s", j.elapsed_secs) } else { j.status.clone() };
        let head_style = if j.running { accent } else { bold };
        let head = format!("• {}  {}  {}", j.id, st, j.command);
        out.extend(markdown::wrap_lines(vec![Span::styled(head, head_style)], width, 2).into_iter().map(RenderLine::from));
        if !j.tail.is_empty() {
            out.extend(markdown::wrap_lines(vec![Span::styled(format!("  {}", j.tail), dim)], width, 2).into_iter().map(RenderLine::from));
        }
    }
    out
}

fn build_view(ui: &mut UiState, text_width: usize) -> (DetailView, bool, usize, usize, usize) {
    let p = ui.palette;
    let dim = Style::default().fg(p.dim);
    let (view, has_toc) = match ui.panel.target.clone() {
        Target::Closed => (DetailView { kind_tag: String::new(), title: String::new(), summary: None, body: Vec::new(), toc: Vec::new() }, false),
        Target::Doc(path) => {
            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("doc").to_string();
            let content = fs::read_to_string(&path).unwrap_or_else(|e| format!("打不开这个文件：{e}"));
            let (_, body_raw) = markdown::strip_frontmatter(&content);
            let est_toc = markdown::count_toc_headings(body_raw, Some(&name)) >= TOC_MIN;
            let (_, _, _, body_w) = toc_layout(est_toc, text_width);
            let doc = markdown::render_doc(ui, &name, &content, body_w, path.parent());
            let has_toc = doc.toc.len() >= TOC_MIN;
            let summary = doc.frontmatter.summary_text().map(|t| Line::styled(t, dim));
            let tag = if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("txt")) { " TXT " } else { " MD " };
            (DetailView { kind_tag: tag.to_string(), title: name, summary, body: doc.lines, toc: doc.toc }, has_toc)
        }
        Target::Notices => {
            let (_, _, _, body_w) = toc_layout(false, text_width);
            // 类别与条数合成一枚顶栏徽章（`通知 4`，空清单只写 `通知`）：不另起摘要行，正文也不复述。
            let kind_tag = if ui.notices.is_empty() { " 通知 ".to_string() } else { format!(" 通知 {} ", ui.notices.len()) };
            (DetailView { kind_tag, title: String::new(), summary: None, body: notices_body(ui, body_w), toc: Vec::new() }, false)
        }
        Target::Jobs => {
            let (_, _, _, body_w) = toc_layout(false, text_width);
            let kind_tag = if ui.jobs_running == 0 { " 后台 ".to_string() } else { format!(" 后台 {} ", ui.jobs_running) };
            (DetailView { kind_tag, title: String::new(), summary: None, body: jobs_body(ui, body_w), toc: Vec::new() }, false)
        }
    };
    let (sidebar, toc_w, toc_take, body_w) = toc_layout(has_toc, text_width);
    (view, sidebar, toc_w, toc_take, body_w)
}

pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    if area.is_empty() || !ui.panel.is_open() { return; }
    frame.render_widget(Clear, area);
    let palette = ui.palette;

    let inner = Rect {
        x: area.x.saturating_add(PAD_X),
        y: area.y.saturating_add(PAD_TOP),
        width: area.width.saturating_sub(PAD_X),
        height: area.height.saturating_sub(PAD_TOP),
    };
    if inner.width < 8 || inner.height < 4 { return; }

    let text_w = inner.width.saturating_sub(TEXT_RESERVE).max(1);
    let text_width = text_w as usize;
    // 每 2s 复查一次文件，但只有时间戳/长度真的变了才重读并重排整篇 markdown。
    let poll_due = ui.panel.cache.as_ref().is_some_and(|c| c.fetched_at.elapsed() >= Duration::from_secs(2));
    let cache_hit = ui.panel.cache.as_ref().is_some_and(|c| {
        c.target == ui.panel.target && c.text_width == text_width
            && (!poll_due || file_stamp(&c.target) == c.stamp)
    });
    if cache_hit {
        if poll_due { if let Some(c) = ui.panel.cache.as_mut() { c.fetched_at = Instant::now(); } }
    } else {
        let (mut view, toc_sidebar, toc_w, toc_take, body_w) = build_view(ui, text_width);
        if !view.body.is_empty() && !view.body.last().is_some_and(|l| l.line.spans.is_empty()) {
            view.body.push(RenderLine::default());
        }
        ui.panel.cache = Some(CachedDetail {
            target: ui.panel.target.clone(), text_width,
            fetched_at: Instant::now(), view, body_w, toc_sidebar, toc_w, toc_take,
            stamp: file_stamp(&ui.panel.target),
        });
    }
    let cached = ui.panel.cache.as_ref().unwrap();
    let (toc_sidebar, toc_w, toc_take, body_w) = (cached.toc_sidebar, cached.toc_w, cached.toc_take, cached.body_w);
    let body_x = inner.x.saturating_add(toc_take as u16);

    let (mut top_y, mut remain_h) = (inner.y, inner.height);
    let (top_line, btn_hits) = build_top_bar(&palette, &cached.view.kind_tag, &cached.view.title, text_width, ui.panel.can_back(), ui.panel.can_forward());
    frame.render_widget(Paragraph::new(vec![top_line]), Rect::new(inner.x, top_y, text_w, 1));
    for (lo, hi, btn) in btn_hits { ui.panel_hits.push((top_y, inner.x.saturating_add(lo), inner.x.saturating_add(hi), btn)); }
    top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);

    if let Some(summary_line) = &cached.view.summary {
        if remain_h >= 3 {
            let clipped = Line::from(paint::clip_spans(summary_line.spans.clone(), text_width));
            frame.render_widget(Paragraph::new(vec![clipped]), Rect::new(inner.x, top_y, text_w, 1));
            top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);
        }
    }
    if remain_h >= 3 {
        let rule = Line::styled("─".repeat(text_width), Style::default().fg(palette.dim).add_modifier(Modifier::DIM));
        frame.render_widget(Paragraph::new(vec![rule]), Rect::new(inner.x, top_y, text_w, 1));
        top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);
    }
    if remain_h >= 2 { top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1); }

    let (total, height) = (cached.view.body.len(), remain_h as usize);
    ui.panel.scroll = ui.panel.scroll.min(total.saturating_sub(height));
    let start = ui.panel.scroll;

    if toc_sidebar {
        draw_toc_sidebar(frame, &palette, inner.x, top_y, toc_w, height, &cached.view.toc, start);
        let sep_col: Vec<Line<'static>> = (0..remain_h)
            .map(|_| Line::styled("│", Style::default().fg(palette.dim).add_modifier(Modifier::DIM))).collect();
        frame.render_widget(Paragraph::new(sep_col), Rect::new(inner.x.saturating_add(toc_w as u16 + 1), top_y, 1, remain_h));
    }
    let body_area = Rect::new(body_x, top_y, body_w as u16, remain_h);
    if !body_area.is_empty() {
        let doc_dir = match &cached.target {
            Target::Doc(path) => path.parent(),
            Target::Closed | Target::Notices | Target::Jobs => None,
        };
        let mut visible = Vec::with_capacity(height);
        let mut wrapped = Vec::with_capacity(height);
        for (i, line) in cached.view.body.iter().skip(start).take(height).enumerate() {
            super::view::line_hits(line, &palette, body_area, i, doc_dir, &ui.cwd, &mut ui.link_hits);
            visible.push(line.line.clone());
            wrapped.push(line.wrapped);
        }
        let _ = cached;
        ui.panel_select.observe(body_area, &visible, &wrapped, false);
        ui.panel_select.paint(&mut visible, &palette);
        frame.render_widget(Paragraph::new(visible), body_area);
    } else {
        ui.panel_select.clear();
    }
    scrollbar_always(frame, inner, total, start, &palette);
}

/// 顶栏：徽章 + 标题在左，右侧三个可点控件（各 1 列、中间 1 列间隔）：《 后退、》 前进、× 关闭；
/// 栈空的那枚不点亮也不给命中区。返回顶栏与按钮列段（相对行首，命中区由 draw 加 x 坐标）。
fn build_top_bar(palette: &crate::theme::Palette, kind_tag: &str, title: &str, width: usize, can_back: bool, can_forward: bool) -> (Line<'static>, Vec<(u16, u16, PanelBtn)>) {
    let (mut spans, mut left_used, dim) = (Vec::new(), 0usize, Style::default().fg(palette.dim));
    let btns: [(PanelBtn, &str, bool); 3] = [(PanelBtn::Back, "‹", can_back), (PanelBtn::Forward, "›", can_forward), (PanelBtn::Close, "×", true)];
    let right_w = btns.len() * 2 - 1;                   // 3 枚 + 2 个间隔
    let show_right = width > left_used + right_w + 2;
    let total_budget = width.saturating_sub(usize::from(show_right) * (right_w + 1));
    let mut title_budget = total_budget;
    if !kind_tag.is_empty() {
        let bw = UnicodeWidthStr::width(kind_tag);
        if total_budget > bw + 5 {
            spans.push(Span::styled(kind_tag.to_string(), Style::default().fg(palette.ink).bg(palette.accent).add_modifier(Modifier::BOLD)));
            spans.push(Span::raw(" "));
            left_used += bw + 1;
            title_budget = total_budget.saturating_sub(bw + 1);
        }
    }
    let shown = paint::fit(title, title_budget);
    left_used += UnicodeWidthStr::width(shown.as_str());
    spans.push(Span::styled(shown, Style::default().fg(palette.self_corner).add_modifier(Modifier::BOLD)));
    let mut hits = Vec::new();
    if !show_right { return (Line::from(spans), hits); }
    let gap = width.saturating_sub(left_used + right_w);
    if gap > 0 { spans.push(Span::raw(" ".repeat(gap))); }
    let mut col = width.saturating_sub(right_w);
    for (i, (btn, glyph, enabled)) in btns.into_iter().enumerate() {
        if i > 0 { spans.push(Span::raw(" ")); col += 1; }
        let style = if enabled { Style::default().fg(palette.accent).add_modifier(Modifier::BOLD) } else { dim };
        spans.push(Span::styled(glyph.to_string(), style));
        if enabled { hits.push((col as u16, (col + 1) as u16, btn)); }
        col += 1;
    }
    (Line::from(spans), hits)
}

#[allow(clippy::too_many_arguments)]
fn draw_toc_sidebar(frame: &mut Frame, palette: &crate::theme::Palette, x: u16, y: u16, width: usize, height: usize, toc: &[TocEntry], scroll: usize) {
    if width == 0 || height == 0 { return; }
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default().fg(palette.accent).add_modifier(Modifier::BOLD);
    let mut lines = Vec::with_capacity(height);
    lines.push(Line::from(Span::styled("目录", dim.add_modifier(Modifier::BOLD))));
    let rows = height - 1;
    let current = toc.iter().rposition(|e| e.line <= scroll);
    let min_level = toc.iter().map(|e| e.level).min().unwrap_or(1);
    let first = if rows > 0 { current.filter(|&c| c >= rows).map_or(0, |c| c + 1 - rows) } else { 0 };
    for (idx, entry) in toc.iter().enumerate().skip(first).take(rows) {
        let active = current == Some(idx);
        let indent = (entry.level.saturating_sub(min_level) as usize).min(2);
        let label = paint::fit(&entry.title, width.saturating_sub(1 + indent));
        let st = if active { accent } else { dim };
        let mut spans = vec![Span::styled(if active { "▍" } else { " " }, st)];
        if indent > 0 { spans.push(Span::raw(" ".repeat(indent))); }
        spans.push(Span::styled(label, st));
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), Rect::new(x, y, width as u16, height as u16));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn panel_keeps_chat_width_and_leaves_two_column_gap() {
        for total in [MIN_TOTAL_WIDTH, 80, 100, 160, 220] {
            let pw = panel_width(total);
            let chat = total - pw - PANEL_GAP;
            assert!(pw >= PANEL_MIN, "面板不小于 {PANEL_MIN} 列：total={total} panel={pw}");
            assert!(chat >= MIN_TRANSCRIPT, "对话区保底 {MIN_TRANSCRIPT} 列：total={total} panel={pw} chat={chat}");
            assert_eq!(chat + PANEL_GAP + pw, total, "对话 + 空隙 + 面板 占满整宽");
        }
        assert_eq!(PANEL_GAP, 2, "面板与对话区之间空 2 列");
        assert_eq!(panel_width(160), 96, "屏宽 160 时面板占 60%，对话留 62 列");
        assert_eq!(panel_width(100), 58, "够窄时先让对话区保底 40 列，面板收缩");
        assert_eq!(MIN_TOTAL_WIDTH, MIN_TRANSCRIPT + PANEL_GAP + PANEL_MIN, "最小总宽＝三块之和");
    }

    #[test]
    fn notices_body_groups_by_source_with_bold_head_line_and_clipped_note() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), "/tmp".into());
        ui.notices = vec![
            crate::notify::Notice { from: "dws".into(), text: "提问未答 1/7 条（10:43，群）：<@x>".into(), md: Some("/tmp/a.md".into()) },
            crate::notify::Notice { from: "goal".into(), text: "goal 10 进行中：已完成 3/256 轮".into(), md: None },
            crate::notify::Notice { from: "goal".into(), text: "goal 7 进行中：已完成 12/256 轮，上轮成功".into(), md: None },
        ];
        let lines = notices_body(&ui, 40);
        let texts: Vec<String> = lines.iter()
            .map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        assert_eq!(texts, vec![
            "▍ dws 1", "  提问未答 1/7 条（10:43，群）", "  <@x>", "  详情 →",
            "", "", "▍ goal 2", "  goal 7 进行中", "  已完成 12/256 轮，上轮成功",
            "", "  goal 10 进行中", "  已完成 3/256 轮",
        ], "按来源分组、组头只一次、组内按编号排、要点与说明分行；格式对不上就不拆列；组间空 2 行、组内空 1 行");
        assert!(lines[3].web.iter().any(|(_, _, u)| u.ends_with("a.md")), "详情仍要点得开");
        let mut small = UiState::new(crate::theme::load(), "tester".into(), "/tmp".into());
        let long_text = "提问未答：".to_string() + &"很长".repeat(12);
        small.notices = vec![crate::notify::Notice { from: "dws".into(), text: long_text.clone(), md: None }];
        let long = notices_body(&small, 20);
        let wrapped: Vec<String> = long[2..].iter()
            .map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        assert!(wrapped.len() > 1, "说明放不下要折行而不是裁掉：{wrapped:?}");
        let joined: String = wrapped.iter().map(|l| l.trim_start()).collect::<String>();
        assert_eq!(joined, long_text.split_once('：').unwrap().1, "折行不丢字：{wrapped:?}");
        assert!(wrapped.iter().all(|l| l.starts_with("  ") && l.width() <= 20), "续行同缩进 2 格且不超宽：{wrapped:?}");
    }

    #[test]
    fn notice_status_words_become_colored_tags_and_eat_the_separator() {
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), "/tmp".into());
        ui.notices = vec![
            // 新文案（轮次只在详情 md 头部）
            crate::notify::Notice { from: "goal".into(), text: "#1 卡住 · 对齐线重构：自动收敛：无待办候选".into(), md: None },
            // 旧文案（中间夹着轮次）：跳过那段，排出来跟新文案一样
            crate::notify::Notice { from: "goal".into(), text: "#7 已完成 · 16/256 轮 · 知识内化".into(), md: None },
        ];
        let lines = notices_body(&ui, 60);
        let texts: Vec<String> = lines.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(texts, vec![
            "▍ goal 2",
            "  #1    卡住   对齐线重构",
            "               自动收敛：无待办候选",
            "",
            "  #7   已完成  知识内化",
        ], "单行：`#N` ＋固定 8 列状态徽章 ＋ 标题；说明行缩到标题列（15 格）对齐标题；旧文案也认：{texts:?}");
        assert!(texts.iter().all(|t| !t.contains("轮")), "列表里不再有轮次：{texts:?}");
        let flat: Vec<_> = lines.iter().flat_map(|l| l.line.spans.iter()).collect();
        for word in ["#1  ", "对齐线重构"] {
            let sp = flat.iter().find(|s| s.content.as_ref() == word).unwrap_or_else(|| panic!("缺 span：{word}"));
            assert!(sp.style.fg == Some(ui.palette.self_corner) && sp.style.add_modifier.contains(Modifier::BOLD), "{word} 该是白+粗");
        }
        let tag = |word: &str| flat.iter().find(|s| s.content.as_ref() == word).cloned();
        let red = tag("  卡住  ").expect("卡住徽章");
        assert_eq!(red.style.fg, Some(Color::Rgb(232, 112, 112)), "徽章文本＝同色系原色（err 红）");
        assert_eq!(red.style.bg, Some(Color::Rgb(51, 25, 25)), "徽章底＝同色系明度 20% 暗底");
        assert!(red.style.add_modifier.contains(Modifier::BOLD));
        let green = tag(" 已完成 ").expect("已完成徽章");
        assert_eq!(green.style.fg, Some(Color::Rgb(72, 199, 116)), "已完成＝online 绿系文本");
        assert_eq!(green.style.bg, Some(Color::Rgb(18, 51, 30)), "已完成＝同色系 20% 暗底");
    }

    #[test]
    fn blocked_and_paused_use_three_char_words_with_the_same_tone() {
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "t".into(), "/tmp".into());
        ui.notices = vec![
            crate::notify::Notice { from: "goal".into(), text: "#9 已卡住 · 2.16.2实践分享".into(), md: None },
            crate::notify::Notice { from: "goal".into(), text: "#12 已暂停 · 挂起的那个".into(), md: None },
        ];
        let lines = notices_body(&ui, 60);
        let texts: Vec<String> = lines.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(texts, vec!["▍ goal 2", "  #9   已卡住  2.16.2实践分享", "", "  #12  已暂停  挂起的那个"],
                   "状态词一律三字（已卡住／已暂停），徽章都占满 8 列：{texts:?}");
        let flat: Vec<_> = lines.iter().flat_map(|l| l.line.spans.iter()).collect();
        let tag = |word: &str| flat.iter().find(|s| s.content.as_ref() == word).cloned();
        let blocked = tag(" 已卡住 ").expect("已卡住徽章（三字正好 8 列）");
        assert_eq!(blocked.style.fg, Some(Color::Rgb(232, 112, 112)), "已卡住＝err 红系文本");
        assert_eq!(blocked.style.bg, Some(Color::Rgb(51, 25, 25)), "已卡住＝同色系 20% 暗底");
        let paused = tag(" 已暂停 ").expect("已暂停徽章");
        assert_eq!(paused.style.fg, Some(Color::Rgb(148, 150, 162)), "已暂停＝dim 灰系文本");
        assert_eq!(paused.style.bg, Some(Color::Rgb(47, 47, 51)), "已暂停＝同色系 20% 暗底");
    }

    #[test]
    fn jobs_panel_renders_running_and_done() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), "/tmp".into());
        assert_eq!(jobs_body(&ui, 40).len(), 1);
        ui.job_items = vec![
            crate::jobs::JobInfo { id: "p1".into(), command: "cargo test".into(), status: "running".into(), running: true, elapsed_secs: 12, tail: "running 10 tests".into() },
            crate::jobs::JobInfo { id: "p2".into(), command: "echo ok".into(), status: "exited: 0".into(), running: false, elapsed_secs: 1, tail: String::new() },
        ];
        let lines: Vec<String> = jobs_body(&ui, 60).into_iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        let joined = lines.join("\n");
        assert!(joined.contains("p1  running · 12s  cargo test"));
        assert!(joined.contains("running 10 tests"));
        assert!(joined.contains("p2  exited: 0  echo ok"));
    }

    #[test]
    fn detail_panel_supports_mouse_selection_and_copy() {
        use ratatui::{backend::TestBackend, Terminal};
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let mut ui = UiState::new(p, "tester".into(), "/tmp".into());
        ui.notices.push(crate::notify::Notice { from: "goal".into(), text: "#1 进行中：详情可复制".into(), md: None });
        ui.panel.switch(Target::Notices);
        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal.draw(|frame| draw(frame, Rect::new(0, 0, 60, 14), &mut ui)).unwrap();
        let buf = terminal.backend().buffer();
        let (rx, ry) = (0..14u16)
            .find_map(|y| (0..60u16).find(|&x| buf[(x, y)].symbol() == "#").map(|x| (x, y)))
            .expect("能找到通知列表里的 #1");
        assert!(ui.panel_select.contains(rx, ry), "panel_select 必须覆盖右侧正文区域");
        super::super::select::down(rx, ry, &mut ui);
        super::super::select::drag(rx + 6, ry, &mut ui);
        let copied = ui.panel_select.selected_text().expect("拖选后应拿到选中文字");
        assert!(copied.contains("#1"), "选中的文字：{copied:?}");
    }
}
