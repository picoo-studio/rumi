//! 宿主终端窗口的背景色：进 TUI 时压成纯黑（OSC 11），退出时复位（OSC 111，回到终端自己的默认色）。
//! 实测 macOS「终端」接受 OSC 11 set 但**不回 query**——读不到原色，所以复位只能交给 OSC 111；
//! iTerm2 / Ghostty / kitty 等同样识得这两条序列。全程 best-effort：写不出去就算了。
//! 在 tmux 里要包一层 DCS passthrough（tmux 3.3+ 的 `allow-passthrough on`，`scripts/tmux.conf` 已开）。

use std::io::Write;

/// OSC 11：把终端背景色设成纯黑。
const DARK: &str = "\x1b]11;#000000\x07";
/// OSC 111：把背景色复位成终端自己的默认（描述文件里的那个颜色）。
const RESET: &str = "\x1b]111\x07";

/// tmux 会把别人不认识的 OSC 吞掉：在它里面得包成 DCS passthrough，且里面的 ESC 要写两遍。
fn wrapped(seq: &str, in_tmux: bool) -> String {
    if !in_tmux { return seq.to_string(); }
    format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
}

fn emit(seq: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(wrapped(seq, std::env::var_os("TMUX").is_some()).as_bytes());
    let _ = out.flush();
}

/// 进 TUI：背景压成纯黑。
pub(crate) fn darken() { emit(DARK); }

/// 退出 TUI：背景复位成终端默认色。
pub(crate) fn restore() { emit(RESET); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequences_are_osc11_to_black_and_osc111_to_reset() {
        assert_eq!(DARK, "\x1b]11;#000000\x07", "OSC 11 带 #RRGGBB 和 BEL");
        assert_eq!(RESET, "\x1b]111\x07", "OSC 111 是复位");
    }

    #[test]
    fn tmux_gets_a_dcs_passthrough_with_doubled_escapes() {
        assert_eq!(wrapped(DARK, false), DARK, "不在 tmux 里原样发");
        assert_eq!(wrapped(DARK, true), "\x1bPtmux;\x1b\x1b]11;#000000\x07\x1b\\", "tmux 里包 DCS，ESC 写两遍");
        assert_eq!(wrapped(RESET, true), "\x1bPtmux;\x1b\x1b]111\x07\x1b\\");
    }
}
