//! 主题和色深分开。默认彩色；弱终端降级，不发 `38;2`。
//! 输入框上下的分割线用德古拉紫。
//! 正文用白，不分自己和别人。↩ 仍用弱灰。256 色的灰走灰阶，不进色立方。
//! 人名一种颜色，走 mention。不按你、别人、rumi、copilot 分色。
//!
//! - `RUMI_COLOR=truecolor|256|16|0` 强制色深，盖过 `NO_COLOR` / `FORCE_COLOR`。
//! - `NO_COLOR` 关闭颜色，除非同时设了 `FORCE_COLOR`。
//! - `FORCE_COLOR=0|1|2|3` → 无色 / 16 / 256 / 真彩。
//! - `RUMI_THEME=gray` 才用灰阶；默认 `color`。`auto` 也是彩色。

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorLevel {
    None,
    Basic,
    Ansi256,
    TrueColor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeKind {
    Color,
    Gray,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub accent: Color,
    pub you: Color,
    pub peer: Color,
    pub self_corner: Color,
    pub dim: Color,
    pub gold: Color,
    pub mist: Color,
    /// Model progress sits between system gray and body white.
    pub summary: Color,
    pub err: Color,
    pub online: Color,
    pub ink: Color,
    /// 行内代码的淡色背景；无色主题为 Reset。
    pub code_bg: Color,
    pub rule: Color,
    pub mention: Color,
    pub reply: Color,
    /// 正文词条 `【X】`：主题紫提亮，靠下划线区分而非强对比。
    pub term: Color,
}

const ACCENT: (u8, u8, u8) = (186, 154, 255);
const YOU: (u8, u8, u8) = (126, 214, 168);
const PEER: (u8, u8, u8) = (126, 196, 232);
const SELF_CORNER: (u8, u8, u8) = (255, 255, 255);
const DIM: (u8, u8, u8) = (128, 128, 140);
const GOLD: (u8, u8, u8) = (214, 178, 92);
const MIST: (u8, u8, u8) = (168, 170, 178);
const SUMMARY: (u8, u8, u8) = (
    MIST.0 + (SELF_CORNER.0 - MIST.0) / 2,
    MIST.1 + (SELF_CORNER.1 - MIST.1) / 2,
    MIST.2 + (SELF_CORNER.2 - MIST.2) / 2,
);
const ERR: (u8, u8, u8) = (232, 112, 112);
const ONLINE: (u8, u8, u8) = (72, 199, 116);
const RULE: (u8, u8, u8) = (189, 147, 249);
const MENTION: (u8, u8, u8) = (90, 170, 255);
/// ACCENT 向白提亮 35%，与正文白差异刻意收窄。
const TERM: (u8, u8, u8) = (
    (ACCENT.0 as u16 + (SELF_CORNER.0 as u16 - ACCENT.0 as u16) * 35 / 100) as u8,
    (ACCENT.1 as u16 + (SELF_CORNER.1 as u16 - ACCENT.1 as u16) * 35 / 100) as u8,
    SELF_CORNER.2,
);
/// 168。灰阶 248 = 8 + 16×10。
const REPLY: (u8, u8, u8) = (168, 168, 168);
/// 行内代码底：略亮于黑底，保证浅色字可读。
const CODE_BG: (u8, u8, u8) = (48, 48, 58);
const CODE_BG_RAMP: u8 = 237;
const REPLY_RAMP: u8 = 248;

pub struct ColorEnv {
    pub no_color: Option<String>,
    pub force_color: Option<String>,
    pub rumi_color: Option<String>,
    pub rumi_theme: Option<String>,
    pub colorterm: Option<String>,
    pub term: Option<String>,
    pub term_program: Option<String>,
}

impl ColorEnv {
    fn get(key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    pub fn from_process() -> Self {
        Self {
            no_color: Self::get("NO_COLOR"),
            force_color: Self::get("FORCE_COLOR"),
            rumi_color: Self::get("RUMI_COLOR"),
            rumi_theme: Self::get("RUMI_THEME"),
            colorterm: Self::get("COLORTERM"),
            term: Self::get("TERM"),
            term_program: Self::get("TERM_PROGRAM"),
        }
    }
}

pub fn load() -> Palette {
    let (theme, level) = detect();
    Palette::resolve(theme, level)
}

pub fn detect() -> (ThemeKind, ColorLevel) {
    detect_from(&ColorEnv::from_process())
}

pub fn detect_from(env: &ColorEnv) -> (ThemeKind, ColorLevel) {
    (theme_of(env.rumi_theme.as_deref()), level_of(env))
}

fn theme_of(raw: Option<&str>) -> ThemeKind {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "gray" | "grey" => ThemeKind::Gray,
        _ => ThemeKind::Color,
    }
}

fn level_of(env: &ColorEnv) -> ColorLevel {
    if let Some(level) = env.rumi_color.as_deref().and_then(parse_level) {
        return level;
    }
    if env.no_color.is_some() && env.force_color.is_none() {
        return ColorLevel::None;
    }
    if let Some(raw) = env.force_color.as_deref() {
        return match raw.trim() {
            "0" | "false" => ColorLevel::None,
            "1" => ColorLevel::Basic,
            "2" => ColorLevel::Ansi256,
            _ => ColorLevel::TrueColor,
        };
    }
    auto_level(env)
}

fn parse_level(raw: &str) -> Option<ColorLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "none" => Some(ColorLevel::None),
        "16" => Some(ColorLevel::Basic),
        "256" => Some(ColorLevel::Ansi256),
        "truecolor" => Some(ColorLevel::TrueColor),
        _ => None,
    }
}

fn auto_level(env: &ColorEnv) -> ColorLevel {
    let term = env.term.as_deref().unwrap_or("").to_ascii_lowercase();
    if term == "dumb" {
        return ColorLevel::None;
    }
    let colorterm = env.colorterm.as_deref().unwrap_or("").to_ascii_lowercase();
    if colorterm == "truecolor" || colorterm == "24bit" {
        return ColorLevel::TrueColor;
    }
    let apple = env.term_program.as_deref() == Some("Apple_Terminal");
    if term.contains("256color") || apple {
        return ColorLevel::Ansi256;
    }
    if term.contains("color")
        || matches!(
            term.as_str(),
            "xterm" | "screen" | "vt100" | "ansi" | "linux"
        )
    {
        return ColorLevel::Basic;
    }
    if term.is_empty() {
        return ColorLevel::None;
    }
    ColorLevel::Basic
}

impl Palette {
    #[cfg(test)]
    pub fn vivid() -> Self {
        Self::resolve(ThemeKind::Color, ColorLevel::TrueColor)
    }

    pub fn resolve(theme: ThemeKind, level: ColorLevel) -> Self {
        if level == ColorLevel::None {
            return Self::plain();
        }
        match theme {
            ThemeKind::Gray => Self::gray(level),
            ThemeKind::Color => Self::color(level),
        }
    }

    fn plain() -> Self {
        Self {
            accent: Color::Reset,
            you: Color::Reset,
            peer: Color::Reset,
            self_corner: Color::Reset,
            dim: Color::Reset,
            gold: Color::Reset,
            mist: Color::Reset,
            summary: Color::Reset,
            err: Color::Reset,
            online: Color::Reset,
            ink: Color::Reset,
            code_bg: Color::Reset,
            rule: Color::Reset,
            mention: Color::Reset,
            reply: Color::Reset,
            term: Color::Reset,
        }
    }

    fn color(level: ColorLevel) -> Self {
        match level {
            ColorLevel::TrueColor => Self {
                accent: rgb(ACCENT),
                you: rgb(YOU),
                peer: rgb(PEER),
                self_corner: rgb(SELF_CORNER),
                dim: rgb(DIM),
                gold: rgb(GOLD),
                mist: rgb(MIST),
                summary: rgb(SUMMARY),
                err: rgb(ERR),
                online: rgb(ONLINE),
                ink: Color::Black,
                code_bg: rgb(CODE_BG),
                rule: rgb(RULE),
                mention: rgb(MENTION),
                reply: rgb(REPLY),
                term: rgb(TERM),
            },
            ColorLevel::Ansi256 => Self {
                accent: idx(ACCENT),
                you: idx(YOU),
                peer: idx(PEER),
                self_corner: idx(SELF_CORNER),
                dim: idx(DIM),
                gold: idx(GOLD),
                mist: idx(MIST),
                summary: idx(SUMMARY),
                err: idx(ERR),
                online: idx(ONLINE),
                ink: Color::Black,
                code_bg: Color::Indexed(CODE_BG_RAMP),
                rule: idx(RULE),
                mention: idx(MENTION),
                reply: Color::Indexed(REPLY_RAMP),
                term: idx(TERM),
            },
            ColorLevel::Basic => Self {
                accent: Color::LightMagenta,
                you: Color::Green,
                peer: Color::Cyan,
                self_corner: Color::White,
                dim: Color::DarkGray,
                gold: Color::Yellow,
                mist: Color::Gray,
                summary: Color::Gray,
                err: Color::Red,
                online: Color::LightGreen,
                ink: Color::Black,
                code_bg: Color::DarkGray,
                rule: Color::LightMagenta,
                mention: Color::LightBlue,
                reply: Color::Gray,
                term: Color::LightMagenta,
            },
            ColorLevel::None => Self::plain(),
        }
    }

    /// 灰阶只走 232..=255。真彩也用 Indexed，避免老 Terminal 把 `38;2` 漂掉。
    fn gray(level: ColorLevel) -> Self {
        match level {
            ColorLevel::Ansi256 | ColorLevel::TrueColor => Self {
                self_corner: Color::Indexed(255),
                accent: Color::Indexed(251),
                you: Color::Indexed(249),
                online: Color::Indexed(246),
                gold: Color::Indexed(245),
                err: Color::Indexed(244),
                peer: Color::Indexed(243),
                mist: Color::Indexed(241),
                summary: Color::Indexed(((241u16 + 255) / 2) as u8),
                dim: Color::Indexed(238),
                ink: Color::Black,
                code_bg: Color::Indexed(236),
                rule: Color::Indexed(238),
                mention: Color::Indexed(253),
                reply: Color::Indexed(REPLY_RAMP),
                term: Color::Indexed(253),
            },
            ColorLevel::Basic => Self {
                self_corner: Color::White,
                accent: Color::White,
                you: Color::Gray,
                online: Color::Gray,
                gold: Color::Gray,
                err: Color::DarkGray,
                peer: Color::DarkGray,
                mist: Color::DarkGray,
                summary: Color::Gray,
                dim: Color::DarkGray,
                ink: Color::Black,
                code_bg: Color::DarkGray,
                rule: Color::DarkGray,
                mention: Color::White,
                reply: Color::Gray,
                term: Color::White,
            },
            ColorLevel::None => Self::plain(),
        }
    }
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn idx(c: (u8, u8, u8)) -> Color {
    Color::Indexed(cube(c))
}

fn cube(c: (u8, u8, u8)) -> u8 {
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let q = |n: u8| {
        STEPS
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| (n as i16 - **s as i16).unsigned_abs())
            .map(|(i, _)| i as u8)
            .unwrap_or(0)
    };
    16 + 36 * q(c.0) + 6 * q(c.1) + q(c.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn term_is_accent_lightened_35_percent_toward_white() {
        assert_eq!(TERM, (210, 189, 255));
        let p = Palette::vivid();
        assert_eq!(p.term, Color::Rgb(210, 189, 255));
        assert_ne!(p.term, p.accent);
    }

    #[test]
    fn term_resolves_at_every_color_level() {
        for level in [ColorLevel::Basic, ColorLevel::Ansi256, ColorLevel::TrueColor] {
            let p = Palette::resolve(ThemeKind::Color, level);
            assert!(!matches!(p.term, Color::Reset), "term @ {level:?}");
            let g = Palette::resolve(ThemeKind::Gray, level);
            assert!(!matches!(g.term, Color::Reset), "gray term @ {level:?}");
        }
        let plain = Palette::resolve(ThemeKind::Color, ColorLevel::None);
        assert!(matches!(plain.term, Color::Reset));
    }
}
