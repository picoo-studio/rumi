mod agent;
mod backups;
mod cli;
mod client;
mod config;
mod device_rpc;
mod device_state;
mod executor;
mod health;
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

#[inline(never)]
pub(crate) fn build_title() -> &'static str {
    concat!(
        "Rumi v",
        env!("CARGO_PKG_VERSION"),
        ".",
        env!("RUMI_BUILD_COMMIT")
    )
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

fn model_report_body(raw: &str) -> &str {
    let text = raw.trim();
    text.strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|body| body.strip_suffix("```"))
        .unwrap_or(text)
}

pub(crate) fn parse_model_report<T: serde::de::DeserializeOwned>(
    raw: &str,
) -> serde_json::Result<T> {
    let body = model_report_body(raw);
    match serde_json::from_str(body) {
        Ok(value) => Ok(value),
        Err(error) => serde_json::from_str(&escape_control_in_strings(body)).map_err(|_| error),
    }
}

/// 模型输出被截断、只剩未闭合的右括号时，补齐收尾结构后重试解析。
/// 截断点落在字符串内部时不猜内容，直接放弃。
pub(crate) fn parse_truncated_model_report<T: serde::de::DeserializeOwned>(
    raw: &str,
) -> Option<T> {
    let body = escape_control_in_strings(model_report_body(raw));
    let closed = close_truncated_json(&body)?;
    serde_json::from_str(&closed).ok()
}

fn close_truncated_json(body: &str) -> Option<String> {
    let mut out = String::with_capacity(body.len() + 8);
    let mut closers = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for ch in body.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '{' => {
                closers.push('}');
                out.push(ch);
            }
            '[' => {
                closers.push(']');
                out.push(ch);
            }
            '}' | ']' => {
                if closers.pop() != Some(ch) {
                    return None;
                }
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    if in_string || closers.is_empty() {
        return None;
    }
    // 截断点可能停在逗号之后，先去掉悬空分隔符再收口。
    let trimmed = out
        .trim_end_matches(|c: char| c.is_whitespace() || c == ',')
        .len();
    out.truncate(trimmed);
    while let Some(closer) = closers.pop() {
        out.push(closer);
    }
    Some(out)
}

/// 模型常把多行正文直接写进 JSON 字符串，裸换行会让整条回执解析失败。
/// 只转义字符串字面量内的控制字符，其余结构保持原样；裸换行本来就是非法
/// JSON，放宽它不会让任何合法回执改变含义。
fn escape_control_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                out.push(ch);
                escaped = true;
            }
            '"' => {
                out.push(ch);
                in_string = false;
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[test]
fn model_reports_tolerate_raw_control_characters_in_strings() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Decision {
        kind: String,
        text: String,
    }
    let raw = "{\"kind\":\"reply\",\"text\":\"第一行\n第二行\t带制表符\"}\n";
    let decision: Decision = parse_model_report(raw).unwrap();
    assert_eq!(decision.kind, "reply");
    assert_eq!(decision.text, "第一行\n第二行\t带制表符");

    // 已正确转义的照旧，不被二次转义。
    let escaped = "{\"kind\":\"reply\",\"text\":\"a\\nb\"}";
    let decision: Decision = parse_model_report(escaped).unwrap();
    assert_eq!(decision.text, "a\nb");

    // 结构本身坏掉时不假装成功。
    assert!(parse_model_report::<Decision>("{\"kind\":\"reply\"").is_err());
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
