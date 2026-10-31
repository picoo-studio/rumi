//! terminal responsibility extracted from the event loop.

use super::*;

pub(super) struct RawTerm {
    pub(super) terminal: Terminal<CrosstermBackend<Stdout>>,
    pub(super) keyboard_enhancement: bool,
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
        })
    }

    pub(super) fn draw(&mut self, f: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.terminal.draw(f)?;
        Ok(())
    }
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
        let _ = self.terminal.backend_mut().flush();
    }
}
