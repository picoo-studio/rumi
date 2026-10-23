//! 拼装。上对话，下底栏。改比例才动这里。

use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{composer, status, suggest, sync_comp, transcript, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    sync_comp(ui);
    let area = frame.area();
    let foot = footer(ui, area.width);
    let foot_h = (foot.len() as u16).clamp(1, area.height.max(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(foot_h)])
        .split(area);
    ui.view_h = chunks[0].height;
    let (lines, marks, replies, names) = transcript::lines(ui, chunks[0].width);
    let height = chunks[0].height as usize;
    let max_off = lines.len().saturating_sub(height);
    if ui.follow {
        ui.scroll = 0;
    }
    ui.scroll = ui.scroll.min(max_off);
    let start = lines.len().saturating_sub(height + ui.scroll);
    ui.ask_marks = marks
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::AskHit {
                x: chunks[0].x.saturating_add(m.col),
                y: chunks[0].y.saturating_add((m.line - start) as u16),
                w: m.w,
                text: m.text,
            })
        })
        .collect();
    ui.reply_marks = replies
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::ReplyHit {
                x: chunks[0].x.saturating_add(m.col),
                y: chunks[0].y.saturating_add((m.line - start) as u16),
                w: m.w,
                text: m.text,
            })
        })
        .collect();
    ui.name_marks = names
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::NameHit {
                x: chunks[0].x.saturating_add(m.col),
                y: chunks[0].y.saturating_add((m.line - start) as u16),
                w: m.w,
                name: m.name,
            })
        })
        .collect();
    let window: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    frame.render_widget(Paragraph::new(window), chunks[0]);
    frame.render_widget(Paragraph::new(foot), chunks[1]);
}

fn footer(ui: &UiState, width: u16) -> Vec<Line<'static>> {
    let cols = width as usize;
    let rule = Line::from(Span::styled(
        "─".repeat(cols),
        Style::default().fg(ui.palette.rule),
    ));
    let mut lines = vec![status::online(ui, cols)];
    lines.extend(suggest::lines(ui, width));
    lines.push(rule.clone());
    lines.extend(composer::lines(ui, cols));
    lines.push(rule);
    lines.push(status::hint(ui, cols));
    lines
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use unicode_width::UnicodeWidthStr;

    use super::super::paint::PROMPT;
    use super::super::tests::{cell_x, cell_y, frame_text, sample};
    use super::super::transcript::SPIN;
    use super::super::{Bubble, Kind};
    use super::draw;
    use crate::protocol::{hhmm, Phase, Scope};

    #[test]
    fn room_frame_shows_thinking() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let mut text = String::new();
        let buf = term.backend().buffer();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                if x > 0
                    && cell.symbol() == " "
                    && UnicodeWidthStr::width(buf[(x - 1, y)].symbol()) >= 2
                {
                    continue;
                }
                text.push_str(cell.symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("正在思考中"), "{text}");
        assert!(!text.contains("..."), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(SPIN.iter().any(|s| text.contains(s)), "{text}");
        assert!(text.contains("bob · copilot"), "{text}");
        let head = text
            .lines()
            .find(|l| l.contains("bob · copilot"))
            .unwrap_or("");
        assert!(head.contains("正在思考中"), "{head}");
        assert!(!head.contains(&hhmm(1_700_000_000_000)), "{head}");
        assert!(!text.contains("任务开"), "{text}");
        let col = UnicodeWidthStr::width(PROMPT) as u16;
        assert_eq!(cell_x(&term, "bob · copilot").unwrap(), col - 1, "{text}");
        let icon = cell_x(&term, "●").unwrap();
        let count = cell_x(&term, "2人").unwrap();
        assert!(icon > 50, "online should sit right, got {icon}");
        assert!(
            count > icon && count - icon <= 2,
            "icon {icon} count {count}"
        );
    }

    #[test]
    fn at_menu_sits_left_online_sits_right() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        ui.input = "@".into();
        ui.cursor = 1;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let menu = cell_x(&term, "@bob").unwrap();
        let agent = cell_x(&term, "@copilot").unwrap();
        let typed = cell_x(&term, "❯").unwrap();
        let at = UnicodeWidthStr::width(PROMPT) as u16;
        assert_eq!(typed, 0, "prompt {typed}\n{text}");
        assert_eq!(menu, at, "mention @ should sit on the typed @\n{text}");
        assert_eq!(agent, menu, "rows should share a column\n{text}");
        assert!(
            cell_y(&term, "●").unwrap() < cell_y(&term, "@bob").unwrap(),
            "{text}"
        );
        assert!(
            cell_y(&term, "@bob").unwrap() < cell_y(&term, "❯").unwrap(),
            "{text}"
        );
        let icon = cell_x(&term, "●").unwrap();
        assert!(icon > 50, "online {icon}");
    }

    #[test]
    fn own_words_sit_right_input_stays_left() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.insert(
            0,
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
        );
        ui.input = "hi".into();
        ui.cursor = 2;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let mine = cell_x(&term, "MINE").unwrap();
        let theirs = cell_x(&term, "登").unwrap();
        let typed = cell_x(&term, "hi").unwrap();
        assert!(mine > 36, "mine {mine}");
        assert_eq!(theirs, typed, "peer text should share the input column");
        assert!(typed < 8, "input {typed}");
        assert_eq!(cell_x(&term, "❯"), Some(0));
        assert!(cell_x(&term, "alice").is_none(), "own name still shown");
    }
}
