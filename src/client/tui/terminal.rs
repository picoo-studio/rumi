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
    pub(super) iterm_key_releases: bool,
    links: Vec<Rect>,
    _modes: TerminalModes,
}

fn keyboard_flags(term_program: Option<&std::ffi::OsStr>) -> KeyboardEnhancementFlags {
    let mut flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
    // Unknown terminals may be iTerm2 reached through SSH without TERM_PROGRAM.
    if term_program.is_some_and(|program| program != std::ffi::OsStr::new("iTerm.app")) {
        flags |= KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
    }
    flags
}

fn iterm_key_releases(
    term_program: Option<&std::ffi::OsStr>,
    keyboard_enhancement: bool,
    multiplexed_or_remote: bool,
) -> bool {
    keyboard_enhancement
        && !multiplexed_or_remote
        && term_program == Some(std::ffi::OsStr::new("iTerm.app"))
}

#[derive(Default)]
struct TerminalModes {
    raw: bool,
    alternate_screen: bool,
    keyboard_enhancement: bool,
    mouse: bool,
    bracketed_paste: bool,
    cursor_hidden: bool,
}

impl TerminalModes {
    fn enter(
        &mut self,
        out: &mut impl Write,
        keyboard_enhancement: Option<KeyboardEnhancementFlags>,
    ) -> io::Result<()> {
        self.alternate_screen = true;
        execute!(out, EnterAlternateScreen)?;
        if let Some(flags) = keyboard_enhancement {
            self.keyboard_enhancement = true;
            execute!(out, PushKeyboardEnhancementFlags(flags))?;
        }
        execute!(out, Clear(ClearType::Purge))?;
        self.mouse = true;
        execute!(out, EnableMouseCapture)?;
        self.bracketed_paste = true;
        execute!(out, EnableBracketedPaste)?;
        self.cursor_hidden = true;
        execute!(out, crossterm::cursor::Hide)
    }

    fn restore(&mut self, out: &mut impl Write) -> io::Result<()> {
        let mut first_error = None;
        macro_rules! restore {
            ($field:ident, $command:expr) => {
                if self.$field {
                    if let Err(error) = execute!(out, $command) {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                    self.$field = false;
                }
            };
        }
        restore!(keyboard_enhancement, PopKeyboardEnhancementFlags);
        restore!(mouse, DisableMouseCapture);
        restore!(bracketed_paste, DisableBracketedPaste);
        restore!(alternate_screen, LeaveAlternateScreen);
        restore!(cursor_hidden, crossterm::cursor::Show);
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for TerminalModes {
    fn drop(&mut self) {
        if let Err(error) = self.restore(&mut io::stdout()) {
            eprintln!("rumi: failed to restore terminal modes: {error}");
        }
        if self.raw {
            if let Err(error) = disable_raw_mode() {
                eprintln!("rumi: failed to disable terminal raw mode: {error}");
            }
        }
    }
}

impl RawTerm {
    pub(super) fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut modes = TerminalModes {
            raw: true,
            ..Default::default()
        };
        let mut stdout = io::stdout();
        let term_program = std::env::var_os("TERM_PROGRAM");
        let keyboard_enhancement = supports_keyboard_enhancement()
            .unwrap_or(false)
            .then(|| keyboard_flags(term_program.as_deref()));
        modes.enter(&mut stdout, keyboard_enhancement)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self {
            terminal,
            iterm_key_releases: iterm_key_releases(
                term_program.as_deref(),
                keyboard_enhancement.is_some(),
                std::env::var_os("TMUX").is_some()
                    || std::env::var_os("STY").is_some()
                    || std::env::var_os("SSH_CONNECTION").is_some(),
            ),
            links: Vec::new(),
            _modes: modes,
        })
    }

    pub(super) fn draw(&mut self, ui: &mut UiState) -> io::Result<()> {
        let completed = self.terminal.draw(|frame| draw(frame, ui))?;
        let mut links = term_links::screen_links(ui, completed.area);
        links.extend(tasks::screen_links(ui));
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
