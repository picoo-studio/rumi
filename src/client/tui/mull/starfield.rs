use std::hash::{DefaultHasher, Hash, Hasher};

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style, Stylize},
    symbols::Marker,
    widgets::{canvas, Paragraph},
    Frame,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{draw_line, Palette, State, REFLECTION};

pub(super) fn move_focus(state: &mut State, by: isize) {
    if !state.pending.is_empty() {
        let index = (state.selected as isize + by).rem_euclid(state.pending.len() as isize);
        state.select(index as usize);
    }
}

pub(super) fn navigate(state: &mut State, dx: i32, dy: i32) {
    let Some((_, focus)) = state.hits.iter().find(|(i, _)| *i == state.selected) else {
        move_focus(state, (dx.signum() + dy.signum()) as isize);
        return;
    };
    let center = |rect: Rect| (i32::from(rect.x + rect.width / 2), i32::from(rect.y));
    let (x, y) = center(*focus);
    let neighbor = state
        .hits
        .iter()
        .filter_map(|(id, hit)| {
            let (nx, ny) = center(*hit);
            let horizontal = nx - x;
            let vertical = ny - y;
            let forward = dx * horizontal + dy * vertical;
            let cross = dx * vertical - dy * horizontal;
            (forward > 0).then_some((*id, forward + 3 * cross.abs()))
        })
        .min_by_key(|(_, distance)| *distance);
    if let Some((id, _)) = neighbor {
        state.select(id);
    } else {
        move_focus(state, (dx.signum() + dy.signum()) as isize);
    }
}

fn clips(text: &str, width: u16) -> String {
    if text.width() <= usize::from(width) {
        return text.into();
    }
    let mut budget = usize::from(width.saturating_sub(1));
    let mut prefix = text
        .chars()
        .take_while(|ch| {
            let w = ch.width().unwrap_or(0);
            if w > budget {
                return false;
            }
            budget -= w;
            true
        })
        .collect::<String>();
    prefix.push('…');
    prefix
}

struct Label {
    intent: Option<usize>,
    rect: Rect,
    text: String,
}

fn labels(state: &State, area: Rect) -> Vec<Label> {
    let cols = (area.width / 20).max(1);
    let spacing = if area.height >= 12 {
        4
    } else if area.height >= 6 {
        3
    } else {
        1
    };
    let capacity = usize::from(cols) * usize::from(area.height / spacing);
    let show_anchor = capacity > 1 || state.pending.is_empty();
    let page = capacity.saturating_sub(usize::from(show_anchor)).max(1);
    let start = state.selected / page * page;
    let visible = state.pending.len().saturating_sub(start).min(page) + usize::from(show_anchor);
    let cell = area.width / cols;
    show_anchor
        .then_some((None, REFLECTION))
        .into_iter()
        .chain(
            state
                .pending
                .iter()
                .enumerate()
                .skip(start)
                .take(page)
                .map(|(i, item)| (Some(i), item.title.as_str())),
        )
        .enumerate()
        .map(|(i, (intent, name))| {
            let mut hash = DefaultHasher::new();
            name.hash(&mut hash);
            let slot = ((2 * i + 1) * capacity / (2 * visible)) as u16;
            let row = slot / cols;
            let col = (slot % cols + row % cols) % cols;
            let text = clips(name, cell.saturating_sub(5).max(1));
            let width = text.width().max(1) as u16;
            let spare = cell.saturating_sub(width);
            let scatter = hash.finish();
            let gutter = spare.min(2);
            let offset = gutter + (scatter % u64::from(spare - gutter + 1)) as u16;
            let x = area.x + col * cell + offset;
            let y = area.y + row * spacing + ((scatter >> 32) % u64::from(spacing)) as u16;
            Label {
                intent,
                rect: Rect::new(x, y, width, 1),
                text,
            }
        })
        .collect()
}

pub(super) fn draw(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    if area.is_empty() {
        return;
    }
    let linked = state.selected_run().is_some() || state.result.is_some();
    let bounds = if area.height >= 9 && area.width >= 30 {
        draw_line(
            frame,
            Rect::new(area.x, area.y, area.width, 1),
            format!(
                "星图    {:02} 意图  /  {:02} 联结",
                state.pending.len(),
                usize::from(linked)
            ),
            palette.dim,
        );
        Rect::new(area.x, area.y + 1, area.width, area.height - 1)
    } else {
        area
    };
    let labels = labels(state, bounds);
    state.hits = labels
        .iter()
        .filter_map(|label| {
            let left = label.rect.x.saturating_sub(1).max(bounds.x);
            label.intent.map(|id| {
                (
                    id,
                    Rect::new(left, label.rect.y, label.rect.right() - left, 1),
                )
            })
        })
        .collect();
    let width = f64::from(bounds.width * 2 - 1);
    let height = f64::from(bounds.height * 4 - 1);
    let point = |rect: Rect| {
        (
            f64::from((rect.x - bounds.x) * 2).max(2.) - 2.,
            height - f64::from((rect.y - bounds.y) * 4 + 1),
        )
    };
    let find = |intent| {
        labels
            .iter()
            .find(|label| label.intent == intent)
            .map(|label| point(label.rect))
    };
    frame.render_widget(
        canvas::Canvas::default()
            .marker(Marker::Braille)
            .x_bounds([0., width])
            .y_bounds([0., height])
            .paint(|ctx| {
                let stars: Vec<_> =
                    (0..(usize::from(bounds.width) * usize::from(bounds.height) / 5).min(260))
                        .map(|i| {
                            (
                                f64::from((i as u32 * 73 + 29) % 509) / 509. * width,
                                f64::from((i as u32 * 137 + 41) % 503) / 503. * height,
                            )
                        })
                        .collect();
                ctx.draw(&canvas::Points {
                    coords: &stars,
                    color: palette.dim,
                });
                if bounds.width >= 22 && bounds.height >= 6 {
                    for (radius, offset) in [(0.34, 0.32), (0.46, 0.55)] {
                        let orbit: Vec<_> = (0..110)
                            .step_by(2)
                            .map(|i| {
                                let t = f64::from(i) / 110. * std::f64::consts::TAU;
                                (
                                    width * (0.5 + radius * t.cos()),
                                    height * (offset + 0.17 * t.sin() + 0.105 * t.cos()),
                                )
                            })
                            .collect();
                        ctx.draw(&canvas::Points {
                            coords: &orbit,
                            color: palette.dim,
                        });
                    }
                }
                ctx.layer();
                if linked {
                    if let (Some(a), Some(b)) = (find(None), find(Some(state.selected))) {
                        thread(ctx, a, b, palette.peer);
                        if let Some(run) = state.selected_run() {
                            let t = (run.started.elapsed().as_millis() % 1050) as f64 / 1050.;
                            let (x, y) = arc(a, b, t);
                            ctx.draw(&canvas::Points {
                                coords: &[(x, y), (x + 1., y), (x, y + 1.)],
                                color: palette.self_corner,
                            });
                        }
                    }
                }
                ctx.layer();
                for label in &labels {
                    let (x, y) = point(label.rect);
                    let focused = label.intent == Some(state.selected);
                    let color = match label.intent {
                        None => palette.accent,
                        Some(_) if focused && linked => palette.peer,
                        Some(_) if focused => palette.self_corner,
                        Some(_) => palette.summary,
                    };
                    let core = [(x, y), (x + 1., y)];
                    let flare = [
                        (x - 1., y),
                        (x, y - 1.),
                        (x + 1., y),
                        (x, y),
                        (x, y + 1.),
                        (x, y + 2.),
                    ];
                    ctx.draw(&canvas::Points {
                        coords: if focused || label.intent.is_none() {
                            &flare
                        } else {
                            &core
                        },
                        color,
                    });
                }
            }),
        bounds,
    );
    for label in labels {
        let mut style = Style::default().fg(match label.intent {
            None => palette.accent,
            Some(id) if id == state.selected && linked => palette.peer,
            Some(_) => palette.body,
        });
        if label.intent == Some(state.selected) {
            style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        } else if label.intent.is_none() {
            style = style.bold();
        }
        frame.render_widget(Paragraph::new(label.text).style(style), label.rect);
    }
}

fn arc(a: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    let lift = ((b.0 - a.0).abs() * 0.18).clamp(3., 12.);
    let bend = if (a.1 + b.1) / 2. > lift { -lift } else { lift };
    (
        a.0 + (b.0 - a.0) * t,
        a.1 + (b.1 - a.1) * t + bend * 4. * t * (1. - t),
    )
}

fn thread(ctx: &mut canvas::Context<'_>, a: (f64, f64), b: (f64, f64), color: Color) {
    let mut prev = a;
    for i in 1..=16 {
        let next = arc(a, b, f64::from(i) / 16.);
        ctx.draw(&canvas::Line {
            x1: prev.0,
            y1: prev.1,
            x2: next.0,
            y2: next.1,
            color,
        });
        prev = next;
    }
}
