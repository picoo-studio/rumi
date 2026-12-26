//! terminal responsibility extracted from the event loop.
//!
//! External URL labels use OSC 8; plain clicks also open http(s) via the system browser.
//! VS Code (1.72+) and iTerm2 (3.1+) open them with Cmd+click on macOS.
//! VS Code uses Alt+click instead when editor.multiCursorModifier is ctrlCmd.
//! RUMI_NO_MOUSE=1 leaves all mouse events with the emulator (keyboard controls remain).
//! Command labels are not OSC 8: plain click opens a new terminal; the dim control copies.
//! Keep mouse capture enabled for command clicks (Enter also opens the selected link).
//! Apple Terminal does not support OSC 8 short-label links; disabling capture cannot add it.

use super::*;
use ratatui::backend::Backend;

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
            // HID 状态与组合会话状态在不同系统版本上并不总是同拍；任一看到 Command 就算按住。
            let flags = unsafe { CGEventSourceFlagsState(0) | CGEventSourceFlagsState(1) };
            return flags & (1 << 20) != 0;
        }
    }
    false
}

/// 剪贴板只有图片时 Apple Terminal 的 Edit>Paste 是灰的，Cmd+V 不往 pty 发一个字节，
/// crossterm 永远收不到粘贴事件：只能自己看本机 HID 的 V 键状态补一次。
/// 只在 macOS 本机启用：SSH 进来时键盘在远端，读本机 HID 没有意义。
pub(super) fn local_paste_enabled() -> bool {
    cfg!(target_os = "macos") && std::env::var_os("SSH_CONNECTION").is_none()
}

/// HID 层 V 键（keycode 9）此刻是否按下。
pub(super) fn v_key_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventSourceKeyState(state: i32, key: u16) -> u8;
        }
        // kCGEventSourceStateHIDSystemState = 0：读硬件键状态，不依赖终端怎么翻译按键。
        if std::env::var_os("SSH_CONNECTION").is_none() {
            // 合成会话状态在部分系统能读到硬件态漏掉的短暂按下；两个来源取或。
            return unsafe { CGEventSourceKeyState(0, 9) != 0 || CGEventSourceKeyState(1, 9) != 0 };
        }
    }
    false
}

/// 当前最前面的 App 是不是终端类。HID 键状态是全局的，在别的 App（浏览器、聊天）里按 Cmd+V
/// 不能往 rumi 输入框贴图：只在终端前面时才自检。查不出来时放行，宁可自检生效。
pub(super) fn frontmost_terminal() -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Some(id) = frontmost_bundle_id() {
            return matches!(
                id.as_str(),
                "com.apple.Terminal"
                    | "com.googlecode.iterm2"
                    | "net.kovidgoyal.kitty"
                    | "org.alacritty"
                    | "com.github.wez.wezterm"
                    | "com.mitchellh.ghostty"
                    | "dev.warp.Warp-Stable"
                    | "co.zeit.hyper"
            );
        }
    }
    true
}

/// 最前面那个 App 的 bundle id（NSWorkspace.frontmostApplication.bundleIdentifier）。
#[cfg(target_os = "macos")]
fn frontmost_bundle_id() -> Option<String> {
    use std::ffi::{c_char, c_void, CStr};

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    // objc_msgSend 是变参的：每个 selector 按自己的真实签名转成函数指针再调。
    unsafe fn send<T>(obj: *mut c_void, sel: &str) -> T {
        let name = std::ffi::CString::new(sel).unwrap();
        let sel = unsafe { sel_registerName(name.as_ptr()) };
        let f: extern "C" fn(*mut c_void, *mut c_void) -> T =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        f(obj, sel)
    }

    unsafe {
        // 不建 autorelease pool 的话，查到的 NSString 和对象会一直攒在非主线程的池子里。
        let pool: *mut c_void = send(
            send::<*mut c_void>(objc_getClass(c"NSAutoreleasePool".as_ptr()), "alloc"),
            "init",
        );
        // sharedWorkspace 是不归调用方所有的单例：不能再对它 autorelease，否则 drain 时释放它。
        let workspace: *mut c_void =
            send(objc_getClass(c"NSWorkspace".as_ptr()), "sharedWorkspace");
        let app: *mut c_void = send(workspace, "frontmostApplication");
        let id: *mut c_void = send(app, "bundleIdentifier");
        let found = if id.is_null() {
            None
        } else {
            let utf8: *const c_char = send(id, "UTF8String");
            if utf8.is_null() {
                None
            } else {
                CStr::from_ptr(utf8).to_str().ok().map(str::to_owned)
            }
        };
        let _: () = send(pool, "drain");
        found
    }
}

pub(super) struct RawTerm {
    pub(super) terminal: Terminal<CrosstermBackend<Stdout>>,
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
        let area = completed.area;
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

#[cfg(test)]
mod tests {
    /// 前台 App 探测的 objc 链路：重复调用不崩（查不到就放行，不阻塞自检）。
    #[cfg(target_os = "macos")]
    #[test]
    fn frontmost_terminal_is_stable_over_repeated_calls() {
        for _ in 0..3 {
            let _ = super::frontmost_terminal();
        }
    }
}
