//! agents responsibility extracted from the event loop.

use super::*;

pub(super) fn machine_name() -> String {
    let raw = cmd_trim("scutil", &["--get", "ComputerName"])
        .or_else(|| cmd_trim("hostname", &["-s"]))
        .unwrap_or_else(|| "rumi".into());
    sanitize_name(&raw)
}

pub(super) fn cmd_trim(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub(super) fn sanitize_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '/')
        .take(24)
        .collect();
    if valid_name(&s) {
        s
    } else {
        "local".into()
    }
}

pub(super) fn configured_bots() -> Vec<String> {
    let data = crate::data_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None));
    crate::agent::tools::bot::list_active_names(&data)
}

#[allow(dead_code)] // 在线人数还没做，先不画。
pub(super) fn online_label(ui: &UiState) -> String {
    if ui.devices.len() > ui.peers.len() {
        format!("{} 端在线", ui.devices.len())
    } else {
        format!("{}人在线", ui.peers.len())
    }
}

pub(super) fn presence_hint(ui: &UiState, name: &str) -> String {
    let mine = name == ui.name;
    let seats: Vec<&Device> = ui.devices.iter().filter(|d| d.name == name).collect();
    if seats.is_empty() {
        return if mine {
            "自己".into()
        } else {
            "在线".into()
        };
    }
    let body = seats
        .iter()
        .map(|d| {
            let label = crate::client::device::presence_label(d.kind, &d.device);
            let with_roles = if d.roles.is_empty() {
                label
            } else {
                format!("{label} [{}]", d.roles.join(","))
            };
            let mut status = Vec::new();
            if let Some(deployment) = &d.deployment {
                status.push(deployment.summary());
            } else if !d.sha.is_empty() {
                status.push(format!("sha {}", d.sha));
            }
            if !d.update_state.is_empty() && d.update_state != "idle" {
                status.push(format!("状态 {}", d.update_state));
            }
            if !d.update_error.is_empty() {
                status.push(format!("失败 {}", d.update_error));
            }
            if status.is_empty() {
                with_roles
            } else {
                format!("{with_roles} · {}", status.join(" · "))
            }
        })
        .collect::<Vec<_>>()
        .join("、");
    if mine {
        format!("自己 · {body}")
    } else {
        body
    }
}
