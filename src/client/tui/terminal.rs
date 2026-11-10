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

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FailFlush {
        output: Vec<u8>,
        flushes: usize,
        fail_at: usize,
    }

    impl Write for FailFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flushes == self.fail_at {
                return Err(io::Error::other("injected flush failure"));
            }
            Ok(())
        }
    }

    #[test]
    fn keyboard_enhancement_is_pushed_and_popped_on_alternate_screen() {
        let mut modes = TerminalModes::default();
        let mut output = Vec::new();
        modes
            .enter(
                &mut output,
                Some(keyboard_flags(Some(std::ffi::OsStr::new("kitty")))),
            )
            .unwrap();
        modes.restore(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let enter = output.find("\x1b[?1049h").unwrap();
        let push = output.find("\x1b[>15u").unwrap();
        let pop = output.find("\x1b[<1u").unwrap();
        let leave = output.find("\x1b[?1049l").unwrap();
        assert!(enter < push && push < pop && pop < leave);
    }

    #[test]
    fn terminal_modes_without_keyboard_enhancement_do_not_change_keyboard_stack() {
        let mut modes = TerminalModes::default();
        let mut output = Vec::new();
        modes.enter(&mut output, None).unwrap();
        modes.restore(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("\x1b[?1049h"));
        assert!(output.contains("\x1b[?1049l"));
        assert!(!output.contains("\x1b[>15u"));
        assert!(!output.contains("\x1b[<1u"));
    }

    #[test]
    fn terminal_modes_restore_after_partial_setup_failure() {
        let mut modes = TerminalModes::default();
        let mut output = FailFlush {
            fail_at: 3,
            ..Default::default()
        };
        assert!(modes
            .enter(
                &mut output,
                Some(keyboard_flags(Some(std::ffi::OsStr::new("kitty"))))
            )
            .is_err());
        modes.restore(&mut output).unwrap();
        let output = String::from_utf8(output.output).unwrap();
        assert!(output.find("\x1b[>15u").unwrap() < output.find("\x1b[<1u").unwrap());
        assert!(output.find("\x1b[<1u").unwrap() < output.find("\x1b[?1049l").unwrap());
    }

    #[test]
    fn terminal_modes_continue_restoring_after_output_failure() {
        let mut modes = TerminalModes::default();
        let mut output = FailFlush::default();
        modes
            .enter(
                &mut output,
                Some(keyboard_flags(Some(std::ffi::OsStr::new("kitty")))),
            )
            .unwrap();
        output.fail_at = output.flushes + 1;
        assert!(modes.restore(&mut output).is_err());
        let output = String::from_utf8(output.output).unwrap();
        assert!(output.contains("\x1b[?1049l"));
        assert!(output.contains("\x1b[?25h"));
    }

    #[test]
    fn iterm_ime_uses_compatible_keyboard_flags_and_restores_them() {
        let mut modes = TerminalModes::default();
        let mut output = Vec::new();
        let flags = keyboard_flags(Some(std::ffi::OsStr::new("iTerm.app")));
        assert_eq!(flags.bits(), 7);
        assert_eq!(keyboard_flags(None).bits(), 7);
        assert_eq!(
            keyboard_flags(Some(std::ffi::OsStr::new("kitty"))).bits(),
            15
        );
        assert!(iterm_key_releases(
            Some(std::ffi::OsStr::new("iTerm.app")),
            true,
            false
        ));
        assert!(!iterm_key_releases(
            Some(std::ffi::OsStr::new("iTerm.app")),
            true,
            true
        ));
        assert!(!iterm_key_releases(None, true, false));
        modes.enter(&mut output, Some(flags)).unwrap();
        modes.restore(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let enter = output.find("\x1b[?1049h").unwrap();
        let push = output.find("\x1b[>7u").unwrap();
        let pop = output.find("\x1b[<1u").unwrap();
        let leave = output.find("\x1b[?1049l").unwrap();
        assert!(enter < push && push < pop && pop < leave);
    }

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
