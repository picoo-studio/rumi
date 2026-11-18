mod agent;
pub mod aide;
mod aide_cli;
mod cli;
mod client;
mod cron_cli;
mod device_cli;
mod device_state;
pub mod evidence;
mod evidence_cli;
mod hub;
mod hub_tunnel;
mod jobs;
mod jobs_cli;
mod notify;
mod prefs;
mod prefs_cli;
mod protocol;
mod release;
mod repo_policy;
mod service_cli;
mod stats_cli;
mod task_cli;
#[cfg(test)]
mod test_util;
mod update;
mod wire;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static DATA: OnceLock<PathBuf> = OnceLock::new();

pub(crate) const BUILD_TITLE: &str = concat!(
    "Rumi v",
    env!("CARGO_PKG_VERSION"),
    ".",
    env!("RUMI_BUILD_COMMIT")
);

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
