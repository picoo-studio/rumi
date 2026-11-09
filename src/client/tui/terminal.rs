//! terminal responsibility extracted from the event loop.

use super::*;
use ratatui::backend::Backend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

pub(super) fn command_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        // SGR mouse reports omit Cmd. Query the local modifier at event capture time.
        // Remote terminals must use their own reported modifiers (or Ctrl).
        if std::env::var_os("SSH_CONNECTION").is_none() {
            return unsafe { CGEventSourceFlagsState(1) & (1 << 20) != 0 };
        }
    }
    false
}

pub(super) struct RawTerm {
    pub(super) terminal: Terminal<CrosstermBackend<Stdout>>,
    pub(super) keyboard_enhancement: bool,
    links: Vec<Rect>,
}

impl RawTerm {
    pub(super) fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        // 滚轮交给会话区，终端不要把进程序前的日志翻出来。
        if keyboard_enhancement {
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                ),
                EnterAlternateScreen,
                Clear(ClearType::Purge),
                EnableMouseCapture,
                EnableBracketedPaste,
                crossterm::cursor::Hide
            )?;
        } else {
            execute!(
                stdout,
                EnterAlternateScreen,
                Clear(ClearType::Purge),
                EnableMouseCapture,
                EnableBracketedPaste,
                crossterm::cursor::Hide
            )?;
        }
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self {
            terminal,
            keyboard_enhancement,
            links: Vec::new(),
        })
    }

    pub(super) fn draw(&mut self, ui: &mut UiState) -> io::Result<()> {
        let completed = self.terminal.draw(|frame| draw(frame, ui))?;
        let links = term_links::screen_links(ui, completed.area);
        let mut runs = self
            .links
            .iter()
            .map(|rect| (None, link_cells(completed.buffer, *rect)))
            .collect::<Vec<_>>();
        runs.extend(
            links
                .iter()
                .map(|(rect, uri)| (Some(uri.clone()), link_cells(completed.buffer, *rect))),
        );
        self.links = links.into_iter().map(|(rect, _)| rect).collect();
        emit_links(self.terminal.backend_mut(), &runs)?;
        Ok(())
    }
}

type LinkRun = (Option<String>, Vec<(u16, u16, Cell)>);

fn link_cells(buffer: &Buffer, rect: Rect) -> Vec<(u16, u16, Cell)> {
    let rect = rect.intersection(buffer.area);
    let mut cells = Vec::new();
    for y in rect.y..rect.bottom() {
        let mut x = rect.x;
        if x > buffer.area.x && UnicodeWidthStr::width(buffer[(x - 1, y)].symbol()) > 1 {
            x -= 1;
        }
        while x < rect.right() {
            let cell = &buffer[(x, y)];
            let width = UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
            cells.push((x, y, cell.clone()));
            x = x.saturating_add(width);
        }
    }
    cells
}

fn emit_links<B: Backend + Write>(backend: &mut B, runs: &[LinkRun]) -> io::Result<()> {
    if runs.is_empty() {
        return Ok(());
    }
    crossterm::queue!(backend, crossterm::cursor::SavePosition)?;
    for (uri, cells) in runs {
        // Repaint old regions without a hyperlink even if ratatui's diff is empty.
        write!(backend, "\x1b]8;;{}\x1b\\", uri.as_deref().unwrap_or(""))?;
        backend.draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)))?;
        write!(backend, "\x1b]8;;\x1b\\")?;
    }
    crossterm::queue!(backend, crossterm::cursor::RestorePosition)?;
    Write::flush(backend)
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        if self.keyboard_enhancement {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }

        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = Write::flush(self.terminal.backend_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_is_written_to_backend_and_wide_cells_do_not_overwrite_labels() {
        let buffer = Buffer::with_lines(["拆分（代价）"]);
        let cells = link_cells(&buffer, Rect::new(0, 0, 4, 1));
        assert_eq!(cells.len(), 2);
        assert_eq!(cells.iter().map(|(x, _, _)| *x).collect::<Vec<_>>(), [0, 2]);
        let uri = "rumi://term/v1/option?task=t&question=q&version=v&option=o";
        let mut bytes = Vec::new();
        {
            let mut backend = CrosstermBackend::new(&mut bytes);
            emit_links(&mut backend, &[(Some(uri.into()), cells)]).unwrap();
        }
        let output = String::from_utf8(bytes).unwrap();
        assert!(output.contains(&format!("\x1b]8;;{uri}\x1b\\")));
        assert_eq!(
            output
                .chars()
                .filter(|ch| !ch.is_ascii())
                .collect::<String>(),
            "拆分"
        );
        assert!(!output.contains("代价"));
        assert!(output.contains("\x1b]8;;\x1b\\"));
    }

    #[test]
    fn old_regions_are_repainted_without_a_link_when_text_does_not_change() {
        let buffer = Buffer::with_lines(["已处理"]);
        let mut bytes = Vec::new();
        {
            let mut backend = CrosstermBackend::new(&mut bytes);
            emit_links(&mut backend, &[(None, link_cells(&buffer, buffer.area))]).unwrap();
        }
        let output = String::from_utf8(bytes).unwrap();
        assert!(output.contains("\x1b]8;;\x1b\\"));
        assert_eq!(
            output
                .chars()
                .filter(|ch| !ch.is_ascii())
                .collect::<String>(),
            "已处理"
        );
        assert!(!output.contains("rumi://"));
    }
}
