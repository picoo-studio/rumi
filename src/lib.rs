mod archive;
mod backends;
mod cli;
mod compact;
mod copilot;
mod device;
mod http;
mod hub;
mod intent;
mod job_loop;
mod jobs;
mod jobs_cli;
mod ledger;
mod local_intent;
pub(crate) mod local_model;
pub(crate) mod offline;
mod perm;
mod prompt;
mod protocol;
mod send;
mod theme;
mod tools;
mod tui;
mod wire;
pub(crate) mod workflow;

#[cfg(test)]
mod core_client;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static DATA: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn set_data(dir: PathBuf) {
    let _ = DATA.set(dir);
}

pub(crate) fn data_dir() -> Option<&'static Path> {
    DATA.get().map(PathBuf::as_path)
}

/// Append one line to `{dir}/error.log`. Returns a short path for the room.
pub(crate) fn log_err(dir: &Path, text: &str) -> String {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("error.log");
    let line = format!("{} {text}\n", protocol::stamp());
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(line.as_bytes())
        });
    short_path(&path)
}

pub(crate) fn log_err_here(text: &str) {
    if let Some(dir) = DATA.get() {
        let _ = log_err(dir, text);
    }
}

pub(crate) fn short_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(rest) = path.strip_prefix(home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    cli::run().await
}
