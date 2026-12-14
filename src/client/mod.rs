//! Client entry points and shared login identity.

use std::path::PathBuf;

mod artifact_receipt;
pub(crate) mod device;
pub(crate) mod execution;
pub(crate) mod handshake;
pub(crate) mod http;
pub(crate) mod mention;
mod run_log;
pub(crate) mod runner;
pub(crate) mod send;
pub(crate) mod term_uri;
pub(crate) mod theme;
pub(crate) mod tui;

pub(crate) fn saved_name() -> Option<String> {
    let text = std::fs::read_to_string(name_file()?).ok()?;
    let name = text.trim();
    rumi_core::protocol::valid_name(name).then(|| name.to_string())
}

fn name_file() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUMI_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("name"));
    }
    let home = std::env::var_os("HOME")?;
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"));
    Some(base.join("rumi").join("name"))
}

fn save_name(name: &str) {
    let Some(path) = name_file() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, name);
}

pub struct ClientOpts {
    pub host: String,
    pub port: u16,
    pub token: String,
    /// `--host` 是命令行显式给的：此时不读也不写 prefer-hub.json。
    pub host_explicit: bool,
    pub name: Option<String>,
    pub allow_tools: bool,
    pub accept_dm: bool,
    pub edit: bool,
    pub data: PathBuf,
}
