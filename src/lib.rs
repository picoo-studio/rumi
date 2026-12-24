mod agent;
mod backups;
mod cli;
mod client;
mod config;
mod device_rpc;
mod device_state;
mod executor;
mod hub;
mod hub_tunnel;
mod integrations;
mod ledger;
mod limits;
mod links;
mod mcp_detect;
mod note_name;
mod notify;
mod onboarding;
mod presentation;
mod process_util;
mod prompts;
mod reach;
mod repo_policy;
mod result_page;
mod security;
mod task_ops;
mod update;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static DATA: OnceLock<PathBuf> = OnceLock::new();

// Keep the changing version stamp out of callers' incremental codegen units.
#[inline(never)]
pub(crate) fn build_commit() -> &'static str {
    env!("RUMI_BUILD_COMMIT")
}

pub(crate) fn set_data(dir: PathBuf) {
    let _ = DATA.set(dir);
}

pub(crate) fn data_dir() -> Option<&'static Path> {
    DATA.get().map(PathBuf::as_path)
}

pub(crate) fn data_dir_or_default() -> PathBuf {
    data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cli::data_dir(None))
}

pub(crate) fn service_log_path(dir: &Path, name: &str) -> PathBuf {
    dir.join("log/service").join(name)
}

pub(crate) fn open_service_log(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Append one line to the service error log. Returns a short path for the room.
pub(crate) fn log_err(dir: &Path, text: &str) -> String {
    let path = service_log_path(dir, "error.log");
    let line = format!("{} {text}\n", rumi_core::protocol::stamp());
    if let Err(error) = open_service_log(&path).and_then(|mut f| {
        use std::io::Write;
        f.write_all(line.as_bytes())
    }) {
        eprintln!("日志 {} 写入失败：{error}", short_path(&path));
    }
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

/// 取首个非空行作为标题来源：文本以空行开头时不再生成空标题。
pub(crate) fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

pub(crate) fn one_line_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
pub(crate) fn heading_line(s: &str) -> String {
    first_line(s).trim_start_matches('#').trim().to_string()
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Keep up to `max` characters before the truncation marker, not including it.
pub(crate) fn clip_prefix_with_ellipsis(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

#[test]
fn prefix_clipping_keeps_the_full_character_budget_before_the_marker() {
    assert_eq!(clip_prefix_with_ellipsis("a界", 2), "a界");
    assert_eq!(clip_prefix_with_ellipsis("a界🙂", 2), "a界…");
    assert_eq!(clip_prefix_with_ellipsis("界", 0), "…");
    assert_eq!(clip_prefix_with_ellipsis("", 0), "");
}

#[test]
fn heading_line_normalizes_first_non_empty_line() {
    assert_eq!(heading_line(""), "");
    assert_eq!(heading_line("   \n\t  "), "");
    assert_eq!(heading_line("  #  hello  \nnext"), "hello");
    assert_eq!(heading_line("\n\n  ##  world  \n#ignored"), "world");
    assert_eq!(heading_line("  plain text  \n#ignored"), "plain text");
}

pub(crate) fn clip_head(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.len() <= max {
        return s.to_string();
    }
    let mut chars = s.char_indices();
    match chars.nth(max - 1) {
        Some((end, _)) if chars.next().is_some() => format!("{}…", &s[..end]),
        _ => s.to_owned(),
    }
}

#[test]
fn clip_head_counts_the_marker_only_when_truncating() {
    assert_eq!(clip_head("界🙂", 2), "界🙂");
    assert_eq!(clip_head("界🙂a", 2), "界…");
    assert_eq!(clip_head("界🙂", 1), "…");
    assert_eq!(clip_head("界🙂", 0), "");
}

#[test]
fn one_line_ws_collapses_whitespace() {
    assert_eq!(one_line_ws("a\t b\nc  d"), "a b c d");
}

#[test]
fn one_line_ws_empty_string_stays_empty() {
    assert_eq!(one_line_ws(""), "");
}

#[test]
fn one_line_ws_whitespace_only_becomes_empty() {
    assert_eq!(one_line_ws(" \t\n\r "), "");
}

#[test]
fn one_line_ws_keeps_single_space_text() {
    assert_eq!(one_line_ws("alpha beta gamma"), "alpha beta gamma");
}

pub(crate) fn clip_ends(s: &str, max: usize) -> String {
    if max == 0 || s.is_empty() {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let keep = max - 1;
    let head_n = keep / 2;
    let tail_n = keep - head_n;
    let mut out: String = s.chars().take(head_n).collect();
    out.push('…');
    if tail_n > 0 {
        out.extend(s.chars().skip(count - tail_n));
    }
    out
}

fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

pub fn cli_main() {
    init_rustls_crypto_provider();
    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("rumi: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = runtime.block_on(run()) {
        eprintln!("rumi: {e}");
        std::process::exit(1);
    }
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    cli::run().await
}

pub fn init_rustls_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
