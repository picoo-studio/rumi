//! 配色与色深：默认彩色（TrueColor / Ansi256），`NO_COLOR` / `TERM=dumb` / `RUMI_COLOR=0` 退回无色。
//! 正文必须够白（对比度优先），层级靠「加粗纯白」与「把次要/补充压暗」拉开：
//! `SELF_CORNER`(255) → `BODY`(232) → `SUMMARY`(154) → `MIST`(122) → `DIM`(104)。

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorLevel { None, Ansi256, TrueColor }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub accent: Color,
    pub you: Color,
    pub peer: Color,
    pub self_corner: Color,
    pub body: Color,
    pub dim: Color,
    pub gold: Color,
    pub mist: Color,
    pub summary: Color,
    pub err: Color,
    pub online: Color,
    pub ink: Color,
    pub code_bg: Color,
    pub rule: Color,
    pub mention: Color,
    pub reply: Color,
}

const PEER: (u8, u8, u8) = (126, 196, 232);
const ACCENT: (u8, u8, u8) = PEER;
const YOU: (u8, u8, u8) = (126, 214, 168);
const SELF_CORNER: (u8, u8, u8) = (255, 255, 255);
const BODY: (u8, u8, u8) = (232, 234, 240);
const DIM: (u8, u8, u8) = (104, 106, 118);
const GOLD: (u8, u8, u8) = (214, 178, 92);
const MIST: (u8, u8, u8) = (122, 125, 137);
const SUMMARY: (u8, u8, u8) = (154, 157, 168);
const ERR: (u8, u8, u8) = (232, 112, 112);
const ONLINE: (u8, u8, u8) = (72, 199, 116);
const RULE: (u8, u8, u8) = PEER;
const MENTION: (u8, u8, u8) = (90, 170, 255);
const REPLY: (u8, u8, u8) = (168, 168, 168);
const CODE_BG: (u8, u8, u8) = (48, 48, 58);

pub fn load() -> Palette { Palette::resolve(detect_level()) }

fn detect_level() -> ColorLevel {
    let get = |k| std::env::var(k).ok();
    if let Some(level) = get("RUMI_COLOR").and_then(|r| match r.trim().to_ascii_lowercase().as_str() {
        "0" | "none" => Some(ColorLevel::None),
        "256" => Some(ColorLevel::Ansi256),
        "truecolor" => Some(ColorLevel::TrueColor),
        _ => None,
    }) { return level; }
    let force = get("FORCE_COLOR");
    if get("NO_COLOR").is_some() && force.is_none() { return ColorLevel::None; }
    if let Some(raw) = force {
        return match raw.trim() {
            "0" | "false" => ColorLevel::None,
            "2" => ColorLevel::Ansi256,
            _ => ColorLevel::TrueColor,
        };
    }
    let term = get("TERM").unwrap_or_default().to_ascii_lowercase();
    if term == "dumb" || term.is_empty() { return ColorLevel::None; }
    let ct = get("COLORTERM").unwrap_or_default().to_ascii_lowercase();
    if ct == "truecolor" || ct == "24bit" { ColorLevel::TrueColor } else { ColorLevel::Ansi256 }
}

impl Palette {
    pub fn resolve(level: ColorLevel) -> Self {
        match level {
            ColorLevel::None => {
                let r = Color::Reset;
                Self { accent: r, you: r, peer: r, self_corner: r, body: r, dim: r, gold: r, mist: r,
                       summary: r, err: r, online: r, ink: r, code_bg: r, rule: r, mention: r, reply: r }
            }
            ColorLevel::TrueColor => Self::mapped(rgb, rgb(BODY), rgb(CODE_BG), rgb(REPLY)),
            ColorLevel::Ansi256 => Self::mapped(idx, Color::Indexed(252), Color::Indexed(237), Color::Indexed(248)),
        }
    }

    fn mapped(f: fn((u8, u8, u8)) -> Color, body: Color, code_bg: Color, reply: Color) -> Self {
        Self {
            accent: f(ACCENT), you: f(YOU), peer: f(PEER), self_corner: f(SELF_CORNER),
            body, dim: f(DIM), gold: f(GOLD), mist: f(MIST), summary: f(SUMMARY), err: f(ERR),
            online: f(ONLINE), ink: Color::Black, code_bg, rule: f(RULE), mention: f(MENTION), reply,
        }
    }
}

fn rgb(c: (u8, u8, u8)) -> Color { Color::Rgb(c.0, c.1, c.2) }
fn idx(c: (u8, u8, u8)) -> Color {
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let q = |n: u8| STEPS.iter().enumerate().min_by_key(|(_, s)| (n as i16 - **s as i16).unsigned_abs()).map_or(0, |(i, _)| i as u8);
    Color::Indexed(16 + 36 * q(c.0) + 6 * q(c.1) + q(c.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lum(c: Color) -> f64 {
        let Color::Rgb(r, g, b) = c else { panic!("需 TrueColor 才能量明度：{c:?}") };
        0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64
    }

    #[test]
    fn gray_ladder_keeps_body_white_and_aside_dark() {
        let p = Palette::resolve(ColorLevel::TrueColor);
        let ladder = [p.self_corner, p.body, p.summary, p.mist, p.dim].map(lum);
        assert!(ladder.windows(2).all(|w| w[0] > w[1]), "阶梯必须严格递减：{ladder:?}");
        assert!(ladder[1] >= 210.0, "正文必须是白的（对比度优先，不能再压灰）：{ladder:?}");
        assert!(ladder[1] - ladder[4] >= 80.0, "二档（正文）与三档（引用/补充）要拉得够开：{ladder:?}");
    }
}
