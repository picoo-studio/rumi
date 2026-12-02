//! 版本号全屏页：把 `agents/` 的职责描述与工具图谱并到一屏读完。
//!
//! 入口是任务页标题行右侧的 `Rumi v…`。整页只有一层滚动，两份文档按固定顺序
//! 接在同一列里，`Esc` / `q` / footer 的 `[返回]` 退回原页。正文取自运行期
//! `{data}/agents/*.md`（可能是本地改过的副本），读不到才退回编译时内嵌的那份，
//! 所以页面上看到的就是模型实际读到的东西。

use std::fs;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::detail;
use super::paint;
use super::UiState;

/// 页面里的文档顺序：先职责，后工具口径。第二列是读不到本地副本时的内嵌版。
const DOCS: [(&str, &str); 2] = [
    ("agents/rumi.md", include_str!("../../../agents/rumi.md")),
    (
        "agents/tool-graph.md",
        include_str!("../../../agents/tool-graph.md"),
    ),
];

/// 滚轮步长：比逐行快一格，比翻页稳一些。
const WHEEL_STEP: usize = 3;

struct Doc {
    label: &'static str,
    text: String,
    /// 正文来自当前数据目录，而不是编译时内嵌。
    local: bool,
}

#[derive(Default)]
pub(super) struct State {
    open: bool,
    scroll: usize,
    /// 上一次绘制算出的滚动上限与视口高度，键盘/滚轮按它们夹住位置。
    max: usize,
    view: u16,
    docs: Vec<Doc>,
    /// footer `[返回]` 的命中矩形；一行放不下时为 None。
    close_hit: Option<Rect>,
}

pub(super) fn is_open(ui: &UiState) -> bool {
    ui.docs.open
}

/// 开页：每次打开都重读一遍，改过 agents 文件不用重启就能看到。
pub(super) fn open_page(ui: &mut UiState) {
    let dir = crate::data_dir().map(Path::to_path_buf);
    ui.docs.docs = DOCS
        .iter()
        .map(|(label, builtin)| load(dir.as_deref(), label, builtin))
        .collect();
    ui.docs.open = true;
    ui.docs.scroll = 0;
}

pub(super) fn close(ui: &mut UiState) {
    ui.docs.open = false;
    ui.docs.scroll = 0;
    ui.docs.close_hit = None;
}

fn load(dir: Option<&Path>, label: &'static str, builtin: &'static str) -> Doc {
    let text = dir
        .map(|dir| dir.join(label))
        .and_then(|path| fs::read_to_string(path).ok());
    match text {
        Some(text) => Doc {
            label,
            text,
            local: true,
        },
        None => Doc {
            label,
            text: builtin.to_string(),
            local: false,
        },
    }
}

/// 全屏页吃掉所有按键：底下是输入框，漏一个键就会被敲成正文。
pub(super) fn key(ui: &mut UiState, key: KeyEvent) -> bool {
    if !ui.docs.open {
        return false;
    }
    if key.kind == KeyEventKind::Release {
        return true;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => close(ui),
        KeyCode::Up => ui.docs.scroll = ui.docs.scroll.saturating_sub(1),
        KeyCode::Down => {
            ui.docs.scroll = ui.docs.scroll.saturating_add(1).min(ui.docs.max);
        }
        code => {
            detail::scroll_key(&mut ui.docs.scroll, ui.docs.max, ui.docs.view, code);
        }
    }
    true
}

pub(super) fn wheel(ui: &mut UiState, kind: MouseEventKind) -> bool {
    if !ui.docs.open {
        return false;
    }
    match kind {
        MouseEventKind::ScrollUp => {
            ui.docs.scroll = ui.docs.scroll.saturating_sub(WHEEL_STEP);
        }
        MouseEventKind::ScrollDown => {
            ui.docs.scroll = ui.docs.scroll.saturating_add(WHEEL_STEP).min(ui.docs.max);
        }
        _ => {}
    }
    true
}

/// 开页时点击一律归本页处理，底下的列表不能同时响应。
pub(super) fn click(ui: &mut UiState, x: u16, y: u16) -> bool {
    if !ui.docs.open {
        return false;
    }
    if ui
        .docs
        .close_hit
        .is_some_and(|rect| rect.contains((x, y).into()))
    {
        close(ui);
    }
    true
}

/// 画全屏页；开着就返回 true，调用方据此不再画底下的页面。
pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, area: Rect) -> bool {
    if !ui.docs.open {
        return false;
    }
    let shell = detail::Shell::open(frame, area, true);
    let width = shell.body.width.max(1) as usize;
    let body_style = Style::default().fg(ui.palette.mist);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (index, doc) in ui.docs.docs.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            format!("── {} ──", doc.label),
            Style::default()
                .fg(ui.palette.gold)
                .add_modifier(Modifier::BOLD),
        )));
        for line in super::markdown::paint_markdown(ui, &doc.text, body_style, width) {
            if line.spans.is_empty() {
                lines.push(Line::default());
                continue;
            }
            for row in paint::wrap_spans_hanging(line.spans, width, line.hang) {
                lines.push(Line::from(row));
            }
        }
    }
    let total = ui.docs.docs.len();
    let local = ui.docs.docs.iter().filter(|doc| doc.local).count();
    let source = match local {
        0 => "编译内嵌版".to_string(),
        n if n == total => "来自数据目录".to_string(),
        n => format!("{n} 份来自数据目录，其余内嵌"),
    };
    let head = vec![
        Line::from(vec![
            Span::styled(
                crate::BUILD_TITLE.to_string(),
                Style::default()
                    .fg(ui.palette.mist)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  · {} 份文档 · {source}", ui.docs.docs.len()),
                Style::default().fg(ui.palette.dim),
            ),
        ]),
        Line::default(),
    ];
    let footer = shell.footer;
    let mut scroll = ui.docs.scroll;
    let painted = shell.paint(frame, ui, &mut scroll, head, lines, None);
    ui.docs.scroll = scroll;
    ui.docs.max = painted.max_scroll;
    ui.docs.view = painted.body.height;
    if let Some(footer) = footer {
        footer_line(frame, ui, footer);
    }
    true
}

/// footer：可点的 `[返回]` 加滚动提示；整行只有一个控件，命中矩形随手记下。
fn footer_line(frame: &mut Frame, ui: &mut UiState, footer: Rect) {
    let label = "  [返回]";
    let hint = "  Esc 返回 · PgUp PgDn 滚动";
    let label_width = Line::raw(label).width() as u16;
    let fits = label_width.saturating_add(Line::raw(hint).width() as u16) <= footer.width;
    let hit = Rect {
        x: footer.x.saturating_add(2),
        width: label_width.saturating_sub(2),
        ..footer
    };
    let (label, hint) = if fits {
        ui.docs.close_hit = Some(hit);
        (label, hint)
    } else {
        // 一行放不下控件就只留按键提示，返回还能用 Esc。
        ui.docs.close_hit = None;
        ("", "Esc 返回 · PgUp PgDn 滚动")
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                label,
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(hint, Style::default().fg(ui.palette.dim)),
        ])),
        footer,
    );
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    fn press(ui: &mut UiState, code: KeyCode) {
        key(ui, KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn rows(ui: &mut UiState, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                assert!(draw(frame, ui, area), "全屏页要自己接住整屏");
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn open_reads_both_documents_and_esc_returns() {
        let mut ui = super::super::tests::sample();
        open_page(&mut ui);
        assert!(is_open(&ui));
        assert_eq!(ui.docs.docs.len(), 2, "职责与工具图谱要一起进页");
        for doc in &ui.docs.docs {
            assert!(doc.text.contains('#'), "{} 缺 Markdown 正文", doc.label);
        }
        press(&mut ui, KeyCode::Esc);
        assert!(!is_open(&ui), "Esc 要退回原页");
    }

    #[test]
    fn page_keeps_other_keys_off_the_composer() {
        let mut ui = super::super::tests::sample();
        open_page(&mut ui);
        press(&mut ui, KeyCode::Char('x'));
        assert!(is_open(&ui), "普通字符不该关页，也不该漏进输入框");
        press(&mut ui, KeyCode::Char('q'));
        assert!(!is_open(&ui), "q 也返回");
    }

    #[test]
    fn one_scroll_reaches_the_tool_graph() {
        let mut ui = super::super::tests::sample();
        open_page(&mut ui);
        let head = rows(&mut ui, 120, 40);
        let head_text = head.join("\n");
        assert!(head_text.contains("agents/rumi.md"), "{head_text}");
        assert!(head_text.contains(crate::BUILD_TITLE), "标题要带版本号");
        // 两份文档同在一列：往下滚就能看到第二份的标题，不用换页。
        let mut seen = false;
        for _ in 0..20 {
            press(&mut ui, KeyCode::PageDown);
            if rows(&mut ui, 120, 40)
                .join("\n")
                .contains("agents/tool-graph.md")
            {
                seen = true;
                break;
            }
        }
        assert!(seen, "同一页往下滚要看得到工具图谱");
        // 宽字符在测试后端里是「汉字 + 空格」两格，比对前先去掉空白。
        let compact: String = rows(&mut ui, 120, 40)
            .join("")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(compact.contains("返回"), "footer 要有返回控件");
    }

    #[test]
    fn scroll_stops_at_the_bottom() {
        let mut ui = super::super::tests::sample();
        open_page(&mut ui);
        rows(&mut ui, 100, 30);
        assert!(ui.docs.max > 0, "两份文档合起来要超过一屏");
        press(&mut ui, KeyCode::End);
        assert_eq!(ui.docs.scroll, ui.docs.max);
        press(&mut ui, KeyCode::PageDown);
        assert_eq!(ui.docs.scroll, ui.docs.max, "到底不再往下走");
        press(&mut ui, KeyCode::Home);
        assert_eq!(ui.docs.scroll, 0);
    }

    #[test]
    fn clicking_back_closes_and_other_clicks_stay_in_the_page() {
        let mut ui = super::super::tests::sample();
        open_page(&mut ui);
        rows(&mut ui, 100, 30);
        let hit = ui.docs.close_hit.expect("返回控件要可点");
        assert!(click(&mut ui, hit.x, hit.y));
        assert!(!is_open(&ui), "点返回要关页");

        open_page(&mut ui);
        rows(&mut ui, 100, 30);
        assert!(click(&mut ui, 1, 2), "开页时点击一律归本页");
        assert!(is_open(&ui), "点正文不该关页");
    }

    #[test]
    fn closed_page_ignores_keys_and_clicks() {
        let mut ui = super::super::tests::sample();
        assert!(!is_open(&ui));
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        ));
        assert!(!click(&mut ui, 1, 1));
    }
}
