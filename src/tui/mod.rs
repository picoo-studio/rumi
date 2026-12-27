//! rumi-styled TUI wired directly to `rig` + `rig-tools`.

mod agent;
mod app;
mod clipboard;
mod detail;
mod detail_doc;
mod history;
mod links;
mod markdown;
mod md_text;
mod paint;
mod platform;
mod view;

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use rig_agent::agent::Agent;
use tokio::sync::mpsc;

use agent::{AgentMsg, apply_agent_msg};
use app::{BadgeKind, UiState, handle_key, insert_text, paste_from_clipboard};
use detail::Target;
use platform::{macos_cmd_down, macos_v_key_down};

const WHEEL_STEP: usize = 3;
const FRAME_MIN: Duration = Duration::from_millis(16);

pub(super) const RUMI: &str = "rumi";

pub(super) fn is_rumi(name: &str) -> bool {
    name.eq_ignore_ascii_case(RUMI)
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

pub(super) fn lead_boundary(text: &str, at: usize) -> bool {
    at == 0 || !name_cont(text[..at].chars().next_back().unwrap_or(' '))
}

pub(super) fn trail_boundary(text: &str, end: usize) -> bool {
    end >= text.len() || !name_cont(text[end..].chars().next().unwrap_or(' '))
}

pub(super) fn token_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().unwrap_or(' ').is_whitespace()
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
    }
}

pub async fn run(agent: Agent, model_name: String, cwd: PathBuf) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let _guard = TermGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let palette = crate::theme::load();
    let mut ui = UiState::new(palette, model_name, cwd);
    ui.load_history();
    let mut events = EventStream::new();
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentMsg>();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut paste_poll = tokio::time::interval(Duration::from_millis(40));
    let mut cmd_v_was_down = false;
    let mut last_draw = Instant::now() - FRAME_MIN;
    let mut dirty = true;

    loop {
        if dirty && last_draw.elapsed() >= FRAME_MIN {
            terminal.draw(|frame| view::draw(frame, &mut ui))?;
            last_draw = Instant::now();
            dirty = false;
        }
        let flush_deadline = dirty.then(|| last_draw + FRAME_MIN);

        tokio::select! {
            maybe_ev = events.next() => {
                let Some(Ok(ev)) = maybe_ev else {
                    break;
                };
                match ev {
                    Event::Key(key) => {
                        handle_key(key, &mut ui, &agent, &tx);
                        if ui.want_update {
                            ui.want_update = false;
                            if ui.update_running {
                                ui.set_toast("更新仍在执行");
                            } else {
                                ui.update_running = true;
                                ui.set_toast("在编译");
                                let tx = tx.clone();
                                let cwd = ui.cwd.clone();
                                tokio::spawn(async move {
                                    let result = tokio::task::spawn_blocking(move || {
                                        crate::update::run_at(
                                            &cwd,
                                            crate::update::UpdateOptions { progress: false },
                                        )
                                    })
                                    .await
                                    .map_err(|e| format!("更新任务失败：{e}"))
                                    .and_then(|res| res);
                                    let _ = tx.send(AgentMsg::UpdateDone(result));
                                });
                            }
                        }
                        dirty = true;
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            if ui.panel.is_open() {
                                ui.panel.scroll = ui.panel.scroll.saturating_sub(WHEEL_STEP);
                            } else {
                                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(WHEEL_STEP);
                            }
                            dirty = true;
                        }
                        MouseEventKind::ScrollDown => {
                            if ui.panel.is_open() {
                                ui.panel.scroll = ui.panel.scroll.saturating_add(WHEEL_STEP);
                            } else {
                                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(WHEEL_STEP);
                            }
                            dirty = true;
                        }
                        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                            if let Some(hit) = ui.status_hits.iter().find(|h| {
                                mouse.row == h.y && mouse.column >= h.x && mouse.column < h.x + h.w
                            }) {
                                match hit.kind {
                                    BadgeKind::Tasks => ui.panel.open(Target::Tasks),
                                    BadgeKind::Notes => ui.panel.open(Target::Notes),
                                }
                                dirty = true;
                            }
                        }
                        _ => {}
                    },
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        if text.is_empty() {
                            paste_from_clipboard(&mut ui);
                        } else {
                            insert_text(&mut ui, &text);
                        }
                        dirty = true;
                    }
                    _ => {}
                }
            }
            maybe_msg = rx.recv() => {
                if let Some(msg) = maybe_msg {
                    apply_agent_msg(msg, &mut ui);
                    dirty = true;
                }
            }
            _ = async {
                if let Some(at) = flush_deadline {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if flush_deadline.is_some() => {
                // Deferred redraw so rapid keystrokes never drop the last character.
            }
            _ = tick.tick(), if ui.toast.is_some() => {
                // Drives toast expiry without flickering the active turn.
                dirty = true;
            }
            _ = paste_poll.tick(), if cfg!(target_os = "macos") && std::env::var_os("SSH_CONNECTION").is_none() => {
                let down = macos_cmd_down() && macos_v_key_down();
                if down && !cmd_v_was_down && !clipboard::has_text() {
                    paste_from_clipboard(&mut ui);
                    dirty = true;
                }
                cmd_v_was_down = down;
            }
        }

        if ui.should_quit {
            ui.cancel_active();
            break;
        }
    }

    Ok(())
}
