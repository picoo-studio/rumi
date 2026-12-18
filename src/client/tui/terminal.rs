//! terminal responsibility extracted from the event loop.
//!
//! External URL labels use OSC 8; rumi never launches their browser handler.
//! VS Code (1.72+) and iTerm2 (3.1+) open them with Cmd+click on macOS.
//! VS Code uses Alt+click instead when editor.multiCursorModifier is ctrlCmd.
//! RUMI_NO_MOUSE=1 leaves all mouse events with the emulator (keyboard controls remain).
//! Command labels are not OSC 8: plain click opens a new terminal; the dim control copies.
//! Keep mouse capture enabled for command clicks (Enter also opens the selected link).
//! Apple Terminal does not support OSC 8 short-label links; disabling capture cannot add it.

use super::*;
use ratatui::backend::Backend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

pub(super) fn mouse_enabled() -> bool {
    std::env::var_os("RUMI_NO_MOUSE").as_deref() != Some(std::ffi::OsStr::new("1"))
}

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
    links: Vec<Rect>,
    _modes: TerminalModes,
}

/// 后台探测终端是否支持 kitty 键盘增强协议；Apple Terminal 已知不支持，直接返回免等超时。
pub(super) fn spawn_keyboard_probe(tx: mpsc::UnboundedSender<Note>) {
    let term_program = std::env::var_os("TERM_PROGRAM");
    if term_program.as_deref() == Some(std::ffi::OsStr::new("Apple_Terminal")) {
        let _ = tx.send(Note::Keyboard(None));
        return;
    }
    std::thread::spawn(move || {
        let flags = supports_keyboard_enhancement()
            .unwrap_or(false)
            .then(|| keyboard_flags(term_program.as_deref()));
        let _ = tx.send(Note::Keyboard(flags));
    });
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
        mouse_capture: bool,
    ) -> io::Result<()> {
        self.alternate_screen = true;
        execute!(out, EnterAlternateScreen)?;
        if let Some(flags) = keyboard_enhancement {
            self.keyboard_enhancement = true;
            execute!(out, PushKeyboardEnhancementFlags(flags))?;
        }
        execute!(out, Clear(ClearType::Purge))?;
        if mouse_capture {
            self.mouse = true;
            execute!(out, EnableMouseCapture)?;
        }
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
        // Native link handlers run in the emulator, not in our mouse event handler.
        // RUMI_NO_MOUSE=1 keeps all clicks/selection there; keyboard navigation is unchanged.
        modes.enter(&mut stdout, None, mouse_enabled())?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self {
            terminal,
            links: Vec::new(),
            _modes: modes,
        })
    }

    /// 键盘增强探测完成后启用；与首帧解耦，不支持协议的终端不再让启动白等两秒。
    pub(super) fn enable_keyboard_enhancement(
        &mut self,
        flags: KeyboardEnhancementFlags,
    ) -> io::Result<()> {
        execute!(io::stdout(), PushKeyboardEnhancementFlags(flags))?;
        self._modes.keyboard_enhancement = true;
        Ok(())
    }

    pub(super) fn draw(&mut self, ui: &mut UiState) -> io::Result<()> {
        let completed = self.terminal.draw(|frame| draw(frame, ui))?;
        // area 是 Copy，先取出来；completed 借用缓冲，不能活到下面的 backend_mut。
        let area = completed.area;
        let links = term_links::screen_links(ui, area);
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
        // 终端光标虽然隐藏，输入法仍按它的位置摆候选框和预编辑文字。
        // ratatui 画完后光标停在最后改动的格子上；进行中加载行每 80 毫秒重画，
        // 光标就落在加载行，输入法文字跟着跑到那里。这里把它放回输入光标处。
        if let Some((x, y)) = ui.input_cursor {
            if area.width > 0 && area.height > 0 {
                let x = x.min(area.right() - 1);
                let y = y.min(area.bottom() - 1);
                self.terminal
                    .backend_mut()
                    .set_cursor_position(ratatui::layout::Position { x, y })?;
            }
        }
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
