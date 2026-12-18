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

#[allow(dead_code)] // 在线人数还没做，先不画。
pub(super) fn online_label(ui: &UiState) -> String {
    if ui.devices.len() > ui.peers.len() {
        format!("{} 端在线", ui.devices.len())
    } else {
        format!("{}人在线", ui.peers.len())
    }
}

pub(super) fn presence_hint(ui: &UiState, name: &str) -> String {
    // 对外不露机器/席位/部署细节：只说是不是自己、在不在线。
    if name == ui.name {
        "自己".into()
    } else {
        "在线".into()
    }
}
