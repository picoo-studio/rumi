//! 详情页外壳：Cron / Notes / Tasks 三页共用的容器、留白、折行与滚动条口径。
//!
//! 一页详情 = Clear + 不滚动头部 + 滚动正文 + [`DETAIL_BOTTOM_PAD`] 行留白 + 可选 1 行 footer。
//! 留白计入正文总长度，所以滚到底时最后一屏正文下面正好留出 pad 行。
//! 滚动条长度口径统一为「正文总行数（含留白）」，不再用 detail_max + 视口高度。

use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::paint;
use super::tasks::Action;
use super::theme::Palette;
use super::UiState;

/// 一页详情的外壳。`open` 时清区并切出可选 footer，正文已经套好 `detail_inner` 留白。
pub(super) struct Shell {
    /// 整页区域（含两侧留白与滚动条预留），滚动条按它定位。
    area: Rect,
    /// 正文阅读区（头部 + 滚动正文），不含 footer。
    pub body: Rect,
    /// 底部固定 1 行的操作控件区；没有可点控件时为 None。
    pub footer: Option<Rect>,
}

/// `paint` 的结果：调用方据此换算点击命中行与滚动位置。
pub(super) struct Painted {
    /// 滚动正文区（不含不滚动头部）。
    pub body: Rect,
    /// 可见首行在折行后行号空间里的位置。
    pub start: usize,
    /// 输入行号 → 折行后首行的映射，点击命中用它换算。
    pub row_of: Vec<usize>,
    /// 正文总行数（含底部留白），滚动条长度口径。
    pub content_length: usize,
    /// 滚动上限。
    pub max_scroll: usize,
}

impl Shell {
    /// 开页：先 Clear，再按 `[Min(0), Length(1)]` 切出 footer，最后统一套阅读区留白。
    pub(super) fn open(frame: &mut Frame, area: Rect, footer: bool) -> Self {
        frame.render_widget(Clear, area);
        let (body, footer) = if footer && area.height > 1 {
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(0), Constraint::Length(1)])
                .split(area);
            (
                paint::detail_inner(parts[0]),
                Some(paint::detail_inner(parts[1])),
            )
        } else {
            (paint::detail_inner(area), None)
        };
        Self { area, body, footer }
    }

    /// 收尾：统一折行（续行顶格，悬挂缩进由调用方先折好）、补底部留白、算滚动上限、
    /// 渲染头部与正文、画滚动条。`head` 是不参与滚动的头部行（Tasks 的标题区），
    /// `reveal` 是必须露出的正文行号（Tasks 的回答焦点）。
    pub(super) fn paint(
        self,
        frame: &mut Frame,
        ui: &mut UiState,
        scroll: &mut usize,
        head: Vec<Line<'static>>,
        lines: Vec<Line<'static>>,
        reveal: Option<usize>,
    ) -> Painted {
        let width = self.body.width.max(1) as usize;
        let height = self.body.height as usize;
        let head_rows = head.len().min(height);
        let view = height.saturating_sub(head_rows);
        let mut row_of = Vec::with_capacity(lines.len());
        let mut wrapped: Vec<Line<'static>> = Vec::new();
        for line in lines {
            row_of.push(wrapped.len());
            if line.spans.is_empty() {
                wrapped.push(Line::default());
                continue;
            }
            for row in paint::wrap_spans_hanging(line.spans, width, 0) {
                wrapped.push(Line::from(row));
            }
        }
        let pad = super::DETAIL_BOTTOM_PAD.min(view.saturating_sub(1));
        wrapped.extend((0..pad).map(|_| Line::default()));
        let content_length = wrapped.len();
        let max_scroll = content_length.saturating_sub(view);
        let mut start = (*scroll).min(max_scroll);
        if let Some(row) = reveal.and_then(|row| row_of.get(row).copied()) {
            if view > 0 {
                if row < start {
                    start = row;
                } else if row >= start.saturating_add(view) {
                    start = row.saturating_sub(view - 1);
                }
            }
        }
        *scroll = start;
        ui.tasks.detail_max = max_scroll;
        let body = Rect {
            y: self.body.y.saturating_add(head_rows as u16),
            height: view as u16,
            ..self.body
        };
        let mut rows: Vec<Line<'static>> = head.into_iter().take(head_rows).collect();
        rows.extend(wrapped.into_iter().skip(start).take(view));
        ui.transcript_origin = (self.body.x, self.body.y);
        ui.transcript_size = (self.body.width, self.body.height);
        ui.selectable_lines = rows
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref().to_string())
                    .collect()
            })
            .collect();
        let rendered = rows
            .into_iter()
            .enumerate()
            .map(|(row, line)| super::frame::highlight_selection(ui, row, line))
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(rendered), self.body);
        paint::scrollbar(
            frame,
            Rect {
                y: body.y,
                height: body.height,
                ..self.area
            },
            content_length,
            start,
            &ui.palette,
        );
        Painted {
            body,
            start,
            row_of,
            content_length,
            max_scroll,
        }
    }
}

/// 空状态：一行说明，不参与滚动。
pub(super) fn empty(frame: &mut Frame, ui: &mut UiState, body: Rect, text: &str) {
    ui.transcript_size = (0, 0);
    ui.selectable_lines.clear();
    ui.tasks.detail_max = 0;
    frame.render_widget(
        Paragraph::new(text.to_string()).style(Style::default().fg(ui.palette.dim)),
        body,
    );
}

/// 分区标题：三页统一成加粗 mist 纯文本；Markdown 的 `###` 只留给正文。
pub(super) fn section_header(title: &str, palette: &Palette) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(palette.mist)
            .add_modifier(Modifier::BOLD),
    ))
}

/// footer 可点控件：`  [名字]` 依次排开，整段可点。
pub(super) fn footer_controls(
    frame: &mut Frame,
    ui: &mut UiState,
    footer: Rect,
    controls: &[(Action, &str)],
) {
    if footer.is_empty() {
        return;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut x = 0u16;
    for (action, name) in controls {
        let label = format!("  [{name}]");
        let w = Line::raw(label.as_str()).width() as u16;
        // 放不下就整条丢，不画半截控件：控件顺序即优先级，调用方把常用的排前面。
        if x.saturating_add(w) > footer.width {
            break;
        }
        spans.push(Span::raw(label));
        ui.tasks.hits.push((
            Rect {
                x: footer.x.saturating_add(x).saturating_add(2),
                width: w.saturating_sub(2),
                ..footer
            },
            action.clone(),
        ));
        x = x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), footer);
}

/// 底栏分隔线：宽度取详情列宽，顶到列的两头，字符与样式跟 current 页同源。
///
/// 这里不套 `detail_inner`：current 页的线是通栏的，详情页对齐它就顶到列边。
pub(super) fn rule(frame: &mut Frame, ui: &UiState, row: Rect) {
    if row.is_empty() {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(row.width as usize),
            Style::default().fg(ui.palette.rule),
        ))),
        row,
    );
}

/// 底栏操作提示行：首列对齐追问输入行的文字起点（跳过 `PROMPT` 宽度），单行 dim。
pub(super) fn hint_row(frame: &mut Frame, ui: &UiState, row: Rect, text: &str) {
    let inner = paint::detail_inner(row);
    let pad = paint::PROMPT.width() as u16;
    if inner.width <= pad {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text.to_string(),
            Style::default().fg(ui.palette.dim),
        ))),
        Rect {
            x: inner.x.saturating_add(pad),
            width: inner.width - pad,
            ..inner
        },
    );
}

/// 详情滚动统一口径：翻页步长 = 视口高度 - 2（至少 1 行），Home/End 直达两端。
pub(super) fn scroll_key(scroll: &mut usize, max: usize, height: u16, code: KeyCode) -> bool {
    let step = (height.saturating_sub(2) as usize).max(1);
    match code {
        KeyCode::PageUp => *scroll = scroll.saturating_sub(step),
        KeyCode::PageDown => *scroll = scroll.saturating_add(step).min(max),
        KeyCode::Home => *scroll = 0,
        KeyCode::End => *scroll = max,
        _ => return false,
    }
    true
}
