//! Stable device label for multi-device presence.
//!
//! The label is not a login. Unqualified dispatch still uses the person's name;
//! device-qualified agent addresses select one matching live connection.
//! The label also lets a reconnect replace the old socket instead of looking
//! like someone new.
//!
//! Limits:
//! - The label is stored in `{data}/device`. The first launch copies the
//!   hostname into that file. Later launches keep the file, so a hostname
//!   change does not by itself mint a new device.
//! - Deleting the file, or joining with an empty label, drops that memory.
//!   An empty label cannot be matched: a second join of the same name is
//!   still `名字已被占用`.
//! - A client may also send a per-process `session`. The same name, label,
//!   and session are one seat: a reconnect replaces that socket only. In-flight
//!   work on that socket is cancelled, the same as a disconnect. The name stays
//!   the assign target, and the room does not get a second "进入".
//! - A different session is another live seat of the same person, even on the
//!   same label. The later join does not kick the earlier one and does not
//!   drop its unread frames. This is how a runner and a person can both be
//!   open on one machine.
//! - Each TUI window generates its own session and retains it across reconnects,
//!   so multiple windows on the same device do not take over one another.
//! - An empty session keeps the old rule: the same name and label are one
//!   seat, and the newer socket replaces the older one.
//! - A different label is a second live client (MacBook and Pixel). Presence
//!   lists both. Dispatch still goes to the seat that joined with `agent`
//!   (the desktop), preferring the one that holds the name.
//! - Silent joins ignore the label and stay out of presence.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use rumi_core::protocol::{sha_prefix_matches, ClientKind};
use serde::{Deserialize, Serialize};

const MAX_CHARS: usize = 32;

pub fn kind_label(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Desktop => "桌面",
        ClientKind::Phone => "手机",
        ClientKind::Unknown => "未知",
    }
}

/// `桌面 · MacBook`, or just `手机` when the label is empty.
pub fn presence_label(kind: ClientKind, device: &str) -> String {
    let kind = kind_label(kind);
    if device.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} · {device}")
    }
}
/// Same limits as a device label. Session ids are generated, not displayed.
pub fn normalize_session(raw: &str) -> String {
    normalize_device(raw)
}

/// Trim, drop `/` and control characters, collapse whitespace, cap at 32 characters.
pub fn normalize_device(raw: &str) -> String {
    let mut out = String::new();
    let mut spaced = false;
    for c in raw.chars() {
        if c.is_control() || c == '/' {
            continue;
        }
        if c.is_whitespace() {
            spaced = !out.is_empty();
            continue;
        }
        if spaced {
            out.push(' ');
            spaced = false;
        }
        out.push(c);
        if out.chars().count() >= MAX_CHARS {
            break;
        }
    }
    out
}

/// Label remembered for this data directory. See the module docs for the limits.
pub fn stable_device(data: &Path) -> String {
    let path = data.join("device");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let label = normalize_device(&text);
        if !label.is_empty() {
            return label;
        }
    }
    let label = hostname_label();
    if label.is_empty() {
        return String::new();
    }
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(path, &label);
    label
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UpdateSnapshot {
    pub sha: String,
    pub update_state: String,
    pub update_error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeProcessInfo {
    pub role: String,
    pub pid: u32,
    pub started_at: String,
    pub build_commit: String,
    pub official_runner: bool,
    pub command: String,
}

fn git_root_from_executable(executable: &Path) -> Option<PathBuf> {
    // Git already searches the ancestors of the executable's directory.
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(executable.parent()?)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&output.stdout);
    let root = root.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

fn resolve_update_repo(executable: Option<&Path>, cwd: &Path) -> PathBuf {
    executable
        .and_then(git_root_from_executable)
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn local_update_snapshot_at(cwd: &Path) -> UpdateSnapshot {
    let mut snapshot = UpdateSnapshot {
        update_state: "idle".into(),
        ..UpdateSnapshot::default()
    };
    let _ = cwd;
    snapshot.sha = short_sha(crate::build_commit());
    if snapshot.sha.is_empty() {
        snapshot.update_state = "unknown".into();
        snapshot.update_error = "无法读取运行版本".into();
    }
    snapshot
}

pub(crate) fn local_update_snapshot() -> UpdateSnapshot {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    local_update_snapshot_at(&cwd)
}

fn run_capture(cwd: &Path, bin: &str, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("{bin} 执行失败：{e}"))
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

pub(crate) fn runtime_matches_target(runtime_sha: &str, target_sha: &str) -> bool {
    let runtime = runtime_sha.trim();
    let target = target_sha.trim();
    !runtime.is_empty() && !target.is_empty() && sha_prefix_matches(runtime, target)
}

pub(crate) fn source_head_sha(cwd: &Path) -> Result<String, String> {
    let output = run_capture(cwd, "git", &["rev-parse", "--verify", "HEAD"])?;
    if !output.status.success() {
        return Err(format!("读取源码提交失败：{}", output.status));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err("读取源码提交失败：HEAD 为空".into());
    }
    Ok(sha)
}

pub(crate) fn update_repo_candidate(cwd: &Path) -> PathBuf {
    let executable = std::env::current_exe().ok();
    resolve_update_repo(executable.as_deref(), cwd)
}

pub(crate) fn resolved_update_repo(cwd: &Path) -> PathBuf {
    let repo = update_repo_candidate(cwd);
    primary_repo(&repo).unwrap_or(repo)
}

pub(crate) fn primary_repo(cwd: &Path) -> Result<PathBuf, String> {
    primary_repo_and_common_dir(cwd).map(|(repo, _)| repo)
}

pub(crate) fn primary_repo_and_common_dir(
    cwd: &Path,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    // A standard common Git directory identifies the same root from any linked worktree.
    if let Ok(output) = run_capture(
        cwd,
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        if let Some(common) = output
            .status
            .success()
            .then(|| std::str::from_utf8(&output.stdout).ok())
            .flatten()
            .and_then(|text| text.strip_suffix('\n'))
            .map(Path::new)
            .filter(|path| {
                path.is_absolute() && path.file_name().is_some_and(|name| name == ".git")
            })
        {
            if let Some(root) = common.parent() {
                // Git directory overrides can resolve differently from the primary checkout.
                let reusable = ["GIT_DIR", "GIT_COMMON_DIR"]
                    .iter()
                    .all(|name| std::env::var_os(name).is_none());
                return Ok((root.to_path_buf(), reusable.then(|| common.to_path_buf())));
            }
        }
    }
    let output = run_capture(cwd, "git", &["worktree", "list", "--porcelain"])?;
    if !output.status.success() {
        return Err("无法确定主仓目录".into());
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .filter(|path| !path.is_empty())
        .map(|root| (PathBuf::from(root), None))
        .ok_or("无法确定主仓目录".into())
}

pub(crate) fn collect_runtime_processes(
    default_data: &Path,
) -> Result<Vec<RuntimeProcessInfo>, String> {
    let registered = crate::device_state::registrations(default_data)?;
    scan_runtime_processes(default_data, &registered)
}

pub(crate) fn scan_runtime_processes(
    default_data: &Path,
    registered: &std::collections::HashMap<u32, rumi_core::protocol::ProcessState>,
) -> Result<Vec<RuntimeProcessInfo>, String> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,lstart=,command="])
        .env("LC_ALL", "C")
        .output();
    let output = output.map_err(|error| format!("读取运行进程失败：{error}"))?;
    if !output.status.success() {
        return Err(format!("读取运行进程失败：{}", output.status));
    }
    let mut rows = Vec::new();
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid_text) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_text.parse::<u32>() else {
            continue;
        };
        let started_tokens: Vec<&str> = parts.by_ref().take(5).collect();
        if started_tokens.len() != 5 {
            continue;
        }
        let command_text = parts.collect::<Vec<_>>().join(" ");
        if command_text.is_empty() {
            continue;
        }
        let started_at = started_tokens.join(" ");
        // PID reuse must not attach an old Rumi registration to a new process.
        let record = registered
            .get(&pid)
            .filter(|process| process.started_at == started_at);
        let is_rumi = command_text
            .split_whitespace()
            .next()
            .and_then(|exe| Path::new(exe).file_stem())
            .is_some_and(|stem| stem == "rumi");
        if record.is_none() && !is_rumi {
            continue;
        }
        let role = if let Some(record) = record {
            record.role.as_str()
        } else if command_has_subcommand(&command_text, "serve") {
            "hub"
        } else if command_has_subcommand(&command_text, "runner") {
            "runner"
        } else if command_text.split_whitespace().nth(1).is_none_or(|arg| {
            arg.starts_with('-') && !matches!(arg, "--version" | "-V" | "--help" | "-h")
        }) {
            "tui"
        } else {
            continue;
        };
        let official_runner =
            role == "runner" && runner_targets_official_hub(&command_text, default_data);
        rows.push(RuntimeProcessInfo {
            role: role.to_string(),
            pid,
            started_at,
            build_commit: record
                .map(|process| process.sha.clone())
                .unwrap_or_else(|| "unknown".into()),
            official_runner,
            command: command_text,
        });
    }
    Ok(rows)
}

pub(crate) fn extract_build_commit(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        if let Some((_, tail)) = token.rsplit_once('.') {
            if is_hex_commit(tail) {
                return Some(short_sha(tail));
            }
        }
        if is_hex_commit(token) {
            return Some(short_sha(token));
        }
    }
    None
}

fn is_hex_commit(text: &str) -> bool {
    let trimmed = text.trim_matches(|c: char| !c.is_ascii_hexdigit());
    !trimmed.is_empty()
        && trimmed.len() >= 7
        && trimmed.chars().all(|c| c.is_ascii_hexdigit())
        && trimmed == text
}

fn command_has_subcommand(command: &str, subcommand: &str) -> bool {
    command
        .split_whitespace()
        .skip(1)
        .any(|token| token == subcommand)
}

fn runner_targets_official_hub(command: &str, default_data: &Path) -> bool {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let host = option_arg(&tokens, "--host").or_else(|| {
        let data_dir = option_arg(&tokens, "--data")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data.to_path_buf());
        load_preferred_hub(&data_dir).ok().and_then(|hub| hub.host)
    });
    host.as_deref().is_some_and(|host| !is_loopback_host(host))
}

fn option_arg(tokens: &[&str], flag: &str) -> Option<String> {
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        if token == flag {
            if let Some(value) = tokens.get(index + 1) {
                return Some((*value).to_string());
            }
            return None;
        }
        if let Some(value) = token.strip_prefix(&(flag.to_string() + "=")) {
            return Some(value.to_string());
        }
        index += 1;
    }
    None
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(&['[', ']'][..])
        .to_ascii_lowercase();
    matches!(normalized.as_str(), "localhost" | "127.0.0.1" | "::1")
}

pub(crate) fn origin_main_sha(cwd: &Path) -> Result<String, String> {
    let output = run_capture(cwd, "git", &["fetch", "origin", "main"])?;
    if !output.status.success() {
        return Err(format!("git fetch 失败：{}", output.status));
    }
    let output = run_capture(cwd, "git", &["rev-parse", "refs/remotes/origin/main"])?;
    if !output.status.success() {
        return Err(format!("读取 origin/main 失败：{}", output.status));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err("FETCH_HEAD 为空".into());
    }
    Ok(sha)
}

pub(crate) fn checkout_fetched_main(cwd: &Path, target_sha: &str) -> Result<(), String> {
    if !matches!(target_sha.len(), 40 | 64) || !target_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("无效的目标提交 SHA".into());
    }
    let branch = run_capture(cwd, "git", &["symbolic-ref", "--short", "HEAD"])?;
    if !branch.status.success() || String::from_utf8_lossy(&branch.stdout).trim() != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }

    let dirty = run_capture(cwd, "git", &["status", "--porcelain"])?;
    if !dirty.status.success() {
        return Err(format!("git status 失败：{}", dirty.status));
    }
    if !String::from_utf8_lossy(&dirty.stdout).trim().is_empty() {
        return Err("工作区不干净，跳过更新".into());
    }

    if source_head_sha(cwd)? != target_sha {
        let merge = run_capture(cwd, "git", &["merge", "--ff-only", target_sha])?;
        if !merge.status.success() {
            return Err(format!("git merge --ff-only 失败：{}", merge.status));
        }

        let source_after = source_head_sha(cwd)?;
        if source_after != target_sha {
            return Err(format!(
                "更新后源码提交不匹配：期望 {target_sha}，实际 {}",
                short_sha(&source_after)
            ));
        }
    }
    Ok(())
}

pub(crate) fn build_release(cwd: &Path, show_progress: bool) -> Result<PathBuf, String> {
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "build",
            "--release",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(cwd);
    if show_progress {
        cargo.stderr(std::process::Stdio::inherit());
    }
    let build = cargo.output().map_err(|e| format!("cargo 执行失败：{e}"))?;
    if !build.status.success() {
        return Err(format!("cargo build --release 失败：{}", build.status));
    }
    built_release_path(&build.stdout)
}

fn built_release_path(output: &[u8]) -> Result<PathBuf, String> {
    #[derive(Deserialize)]
    #[serde(tag = "reason", rename_all = "kebab-case")]
    enum Message {
        CompilerArtifact {
            target: Target,
            executable: Option<PathBuf>,
        },
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    struct Target {
        name: String,
        kind: Vec<String>,
    }

    let mut path = None;
    for line in output
        .split(|&byte| byte == b'\n')
        .filter(|line| line.starts_with(b"{"))
    {
        let msg = serde_json::from_slice::<Message>(line)
            .map_err(|error| format!("读取 Cargo 构建结果失败：{error}"))?;
        if let Message::CompilerArtifact {
            target,
            executable: Some(exe),
        } = msg
        {
            if target.name == "rumi" && target.kind.iter().any(|kind| kind == "bin") {
                if path.as_ref().is_some_and(|previous| previous != &exe) {
                    return Err("Cargo 返回多个 Rumi 可执行产物".into());
                }
                path = Some(exe);
            }
        }
    }
    path.ok_or_else(|| "Cargo 未返回 Rumi 可执行产物".into())
}

#[cfg(test)]
#[test]
fn release_path_comes_from_the_rumi_executable_artifact() {
    let output = br#"
{"reason":"compiler-artifact","target":{"name":"helper","kind":["bin"]},"executable":"/target/release/helper"}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["bin"]},"executable":"/custom/target-triple/release/rumi","fresh":true}
{"reason":"build-finished","success":true}
"#;
    assert_eq!(
        built_release_path(output).unwrap(),
        PathBuf::from("/custom/target-triple/release/rumi")
    );
    assert!(built_release_path(br#"{"reason":"build-finished","success":true}"#).is_err());
}

fn hostname_label() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
        let label = normalize_device(&text);
        if !label.is_empty() {
            return label;
        }
    }
    let output = std::process::Command::new("hostname").arg("-s").output();
    let Ok(output) = output else {
        return String::new();
    };
    if !output.status.success() {
        return String::new();
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return String::new();
    };
    normalize_device(&text)
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreferredHub {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub token: Option<String>,
    /// L2 候选链：主地址连不上时按序再试。缺省为空＝只用主地址（老文件原样可用）。
    #[serde(default)]
    pub fallback: Vec<PreferredHub>,
}

/// hub 缺省端口，候选没写 port 时用它。
pub(crate) const DEFAULT_HUB_PORT: u16 = 8787;

/// 候选链上的一跳：地址加上该地址要用的口令（本机候选换 hub.token）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubCandidate {
    pub host: String,
    pub port: u16,
    pub token: String,
}

/// One target for RPCs. Do not retry on other hubs: a write may already have landed.
pub(crate) fn rpc_target(data: &Path, unavailable: &str) -> Result<HubCandidate, String> {
    let hub = load_preferred_hub(data)?;
    let mut address = hub
        .host
        .as_deref()
        .and_then(rpc_host)
        .map(|host| (host, hub.port.unwrap_or(DEFAULT_HUB_PORT)));
    if address.is_none() {
        address = crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .and_then(|launch| rpc_host(&launch.host).map(|host| (host, launch.port)));
    }
    let (host, port) = address.ok_or_else(|| {
        format!(
            "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），{unavailable}"
        )
    })?;
    let token = hub
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or_else(|| crate::config::hub_token(data))
        .unwrap_or_default();
    Ok(HubCandidate { host, port, token })
}

fn rpc_host(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified())
    {
        return Some("127.0.0.1".into());
    }
    Some(host.to_string())
}

impl HubCandidate {
    pub(crate) fn label(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// 候选链 = 主地址 + `prefer-hub.json` 的 `fallback`（缺省为空，即只用主地址）。
/// 主地址始终在链首；每轮重连都从链首重跑，主 hub 恢复即自然回到主 hub。
/// 按 (host, port) 去重，同一个地址不重复打。
pub(crate) fn hub_candidates(data: &Path, host: &str, port: u16, token: &str) -> Vec<HubCandidate> {
    let preferred = load_preferred_hub(data).unwrap_or_else(|error| {
        crate::log_err_here(&format!("候选链读配置失败，仅用主 hub: {error}"));
        PreferredHub::default()
    });
    let mut candidates = vec![HubCandidate {
        host: host.to_string(),
        port,
        token: token.to_string(),
    }];
    for fallback in &preferred.fallback {
        let Some(fallback_host) = fallback
            .host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
        else {
            continue;
        };
        let candidate = HubCandidate {
            host: fallback_host.to_string(),
            port: fallback.port.unwrap_or(DEFAULT_HUB_PORT),
            token: fallback_token(data, &preferred, fallback, fallback_host, token),
        };
        let duplicate = candidates
            .iter()
            .any(|known| known.host == candidate.host && known.port == candidate.port);
        if !duplicate {
            candidates.push(candidate);
        }
    }
    candidates
}

/// 切候选要同步切口令：本机候选走 `hub.token`，拿主 hub 口令去打本机 hub 会被鉴权拒。
fn fallback_token(
    data: &Path,
    preferred: &PreferredHub,
    fallback: &PreferredHub,
    host: &str,
    main_token: &str,
) -> String {
    let own = |token: Option<&str>| {
        token
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
    };
    if let Some(token) = own(fallback.token.as_deref()) {
        return token;
    }
    if is_loopback_host(host) {
        if let Some(token) = local_hub_token(data) {
            return token;
        }
    }
    own(preferred.token.as_deref()).unwrap_or_else(|| main_token.to_string())
}

pub(crate) fn load_preferred_hub(data: &Path) -> Result<PreferredHub, String> {
    // 合并文件的 prefer_hub 节优先；没有这一节才读单独的 prefer-hub.json。
    if let Some(value) = crate::config::section(data, "prefer_hub", "prefer-hub.json") {
        let label = format!("{} 的 prefer_hub 节", crate::config::CONFIG_FILE);
        let mut hub: PreferredHub = serde_json::from_value(value).map_err(|e| {
            format!("{label} 无效（{e}）：仅支持 host/token 字符串、port 整数（1-65535）、fallback 数组")
        })?;
        validate_preferred_hub(&label, &mut hub)?;
        for fallback in &mut hub.fallback {
            validate_preferred_hub(&label, fallback)?;
        }
        return Ok(hub);
    }
    let path = data.join("prefer-hub.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PreferredHub::default());
        }
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    let mut hub: PreferredHub = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "{} 无效（行 {}，列 {}）：仅支持 host/token 字符串、port 整数（1-65535）、fallback 数组",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let label = path.display().to_string();
    validate_preferred_hub(&label, &mut hub)?;
    for fallback in &mut hub.fallback {
        validate_preferred_hub(&label, fallback)?;
    }
    Ok(hub)
}

fn validate_preferred_hub(label: &str, hub: &mut PreferredHub) -> Result<(), String> {
    if let Some(host) = &mut hub.host {
        *host = host.trim().to_string();
        if !valid_hub_host(host) {
            return Err(format!(
                "{label} 的 host 无效：须为主机名或 IP，不含协议、端口或路径"
            ));
        }
    }
    if hub.port == Some(0) {
        return Err(format!("{label} 的 port 须为 1-65535"));
    }
    Ok(())
}

/// 本机 hub 的口令口径：先 `hub.token` 再 `token`，都没有就 None（与 fallback 同一套）。
pub(crate) fn local_hub_token(data: &Path) -> Option<String> {
    for name in ["hub.token", "token"] {
        match crate::cli::read_trimmed_token_file(&data.join(name)) {
            Ok(Some(token)) => return Some(token),
            Ok(None) => {}
            Err(_) => {}
        }
    }
    None
}

/// host 只认主机名或 IP：`/hub <host[:port]>` 与 prefer-hub.json 共用这一套规则。
pub(crate) fn valid_hub_host(host: &str) -> bool {
    let is_ip = host.parse::<std::net::IpAddr>().is_ok();
    let is_hostname = !host.is_empty()
        && host.len() <= 253
        && host.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    is_ip || is_hostname
}

/// 写回 prefer-hub.json：只换主地址（host/port/token），原 fallback 数组原样保留，权限 600。
/// 合并文件有 `prefer_hub` 节时这份文件读不到，要不要写由调用方判（这里只负责写）。
pub(crate) fn save_preferred_hub(
    data: &Path,
    host: &str,
    port: u16,
    token: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(data).map_err(|e| format!("创建配置目录失败: {e}"))?;
    let path = data.join("prefer-hub.json");
    let mut hub: PreferredHub = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} 现在不是合法 JSON（{e}），不覆盖", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PreferredHub::default(),
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    hub.host = Some(host.to_string());
    hub.port = Some(port);
    hub.token = (!token.trim().is_empty()).then(|| token.trim().to_string());
    let mut text = serde_json::to_string_pretty(&hub)
        .map_err(|e| format!("序列化 prefer-hub.json 失败: {e}"))?;
    text.push('\n');
    let tmp = data.join("prefer-hub.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入 prefer-hub.json 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置 prefer-hub.json 权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 prefer-hub.json 失败: {e}")
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct LinkedDevices {
    pub synced_ms: u64,
    pub devices: Vec<String>,
    pub roles: BTreeMap<String, Vec<String>>,
    pub mcp_servers: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LinkedDevicesCompat {
    Current(LinkedDevices),
    Legacy {
        #[serde(default)]
        synced_ms: u64,
        #[serde(default)]
        devices: Vec<String>,
    },
}

pub(crate) fn linked_devices_path(data: &Path) -> PathBuf {
    data.join("linked-devices.json")
}

pub(crate) fn linked_device_count(data: &Path) -> usize {
    load_linked_devices(data).devices.len()
}

pub(crate) fn load_linked_devices(data: &Path) -> LinkedDevices {
    let path = linked_devices_path(data);
    let Ok(bytes) = std::fs::read(path) else {
        return LinkedDevices::default();
    };
    let Ok(parsed) = serde_json::from_slice::<LinkedDevicesCompat>(&bytes) else {
        return LinkedDevices::default();
    };
    let mut linked = match parsed {
        LinkedDevicesCompat::Current(current) => current,
        LinkedDevicesCompat::Legacy { synced_ms, devices } => LinkedDevices {
            synced_ms,
            devices,
            roles: BTreeMap::new(),
            mcp_servers: BTreeMap::new(),
        },
    };
    linked.devices = normalize_devices(linked.devices);
    linked.roles = normalize_roles(linked.roles, &linked.devices);
    linked.mcp_servers = normalize_mcp_servers(linked.mcp_servers, &linked.devices);
    linked
}

pub(crate) fn save_linked_devices(data: &Path, devices: Vec<String>) -> Result<usize, String> {
    let list = normalize_devices(devices);
    let linked = load_linked_devices(data);
    let roles = normalize_roles(linked.roles, &list);
    let mcp_servers = normalize_mcp_servers(linked.mcp_servers, &list);

    let payload = LinkedDevices {
        synced_ms: rumi_core::protocol::now_ms(),
        devices: list,
        roles,
        mcp_servers,
    };
    let bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("序列化 linked-devices 失败: {e}"))?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let path = linked_devices_path(data);
    let tmp = data.join("linked-devices.json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("写入配置失败: {e}")
    })?;
    Ok(payload.devices.len())
}

pub(crate) fn device_roles(data: &Path, device: &str) -> Vec<String> {
    let device = normalize_device(device);
    if device.is_empty() {
        return Vec::new();
    }
    load_linked_devices(data)
        .roles
        .get(&device)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn set_device_roles(
    data: &Path,
    device: &str,
    roles: Vec<String>,
) -> Result<(), String> {
    let device = normalize_device(device);
    if device.is_empty() {
        return Err("设备名不能为空".into());
    }
    let mut linked = load_linked_devices(data);
    if !linked.devices.iter().any(|name| name == &device) {
        linked.devices.push(device.clone());
        linked.devices.sort();
        linked.devices.dedup();
    }
    let roles = normalize_role_list(roles);
    if roles.is_empty() {
        linked.roles.remove(&device);
    } else {
        linked.roles.insert(device.clone(), roles);
    }
    linked.roles = normalize_roles(std::mem::take(&mut linked.roles), &linked.devices);
    linked.mcp_servers =
        normalize_mcp_servers(std::mem::take(&mut linked.mcp_servers), &linked.devices);
    linked.synced_ms = rumi_core::protocol::now_ms();
    let bytes =
        serde_json::to_vec(&linked).map_err(|e| format!("序列化 linked-devices 失败: {e}"))?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let path = linked_devices_path(data);
    let tmp = data.join("linked-devices.json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("写入配置失败: {e}")
    })?;
    Ok(())
}

pub(crate) fn device_mcp_servers(data: &Path, device: &str) -> Vec<String> {
    let device = normalize_device(device);
    if device.is_empty() {
        return Vec::new();
    }
    load_linked_devices(data)
        .mcp_servers
        .get(&device)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn device_has_mcp_server(data: &Path, device: &str, server: &str) -> bool {
    let server = normalize_mcp_server(server);
    if server.is_empty() {
        return false;
    }
    device_mcp_servers(data, device)
        .iter()
        .any(|current| current == &server)
}

pub(crate) fn devices_with_mcp_server(data: &Path, server: &str) -> Vec<String> {
    let server = normalize_mcp_server(server);
    if server.is_empty() {
        return Vec::new();
    }
    let linked = load_linked_devices(data);
    linked
        .devices
        .into_iter()
        .filter(|device| {
            linked
                .mcp_servers
                .get(device)
                .is_some_and(|servers| servers.iter().any(|name| name == &server))
        })
        .collect()
}

pub(crate) fn normalize_mcp_server(raw: &str) -> String {
    let mut out = String::new();
    let mut sep = false;
    for c in raw.trim().chars() {
        if c.is_control() || c == '/' {
            continue;
        }
        if c.is_whitespace() {
            if !out.is_empty() {
                sep = true;
            }
            continue;
        }
        if sep {
            out.push('-');
            sep = false;
        }
        out.push(c.to_ascii_lowercase());
        if out.len() >= 96 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

pub(crate) fn mcp_config_path(data: &Path) -> PathBuf {
    data.join("mcp.json")
}

pub(crate) fn prepare_mcp_config(data: &Path) -> Result<Option<String>, String> {
    let target = mcp_config_path(data);
    if target.is_file() {
        return read_mcp_config_file(&target).map(Some);
    }
    let source = std::env::var_os("RUMI_MCP_CONFIG")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".copilot/mcp-config.json"))
                .filter(|path| path.is_file())
        });
    if let Some(source) = source.filter(|path| path != &target) {
        let config = read_mcp_config_file(&source)?;
        save_mcp_config(data, &config)?;
        return Ok(Some(config));
    }
    Ok(None)
}

pub(crate) fn save_mcp_config(data: &Path, config: &str) -> Result<(), String> {
    let normalized = normalize_mcp_config(config)?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建 MCP 配置目录失败: {e}"))?;
    let path = mcp_config_path(data);
    let tmp = data.join("mcp.json.tmp");
    std::fs::write(&tmp, normalized).map_err(|e| format!("写入 MCP 配置失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置 MCP 配置权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 MCP 配置失败: {e}")
    })
}

pub(crate) fn import_mcp_config_if_missing(data: &Path, config: &str) -> Result<bool, String> {
    if mcp_config_path(data).is_file() {
        return Ok(false);
    }
    save_mcp_config(data, config)?;
    Ok(true)
}

fn normalize_mcp_config(config: &str) -> Result<String, String> {
    if config.len() > 1024 * 1024 {
        return Err("MCP 配置超过 1 MiB 限制".into());
    }
    let mut value: serde_json::Value =
        serde_json::from_str(config).map_err(|_| "MCP 配置 JSON 不合法".to_string())?;
    let Some(root) = value.as_object_mut() else {
        return Err("MCP 配置必须是 JSON 对象".into());
    };
    let key = if root.contains_key("mcpServers") {
        "mcpServers"
    } else if root.contains_key("servers") {
        "servers"
    } else {
        return Err("MCP 配置缺少 mcpServers/servers 对象".into());
    };
    let Some(servers) = root.get_mut(key).and_then(serde_json::Value::as_object_mut) else {
        return Err("MCP 配置缺少 mcpServers/servers 对象".into());
    };
    for server in servers.values_mut() {
        let Some(item) = server.as_object_mut() else {
            continue;
        };
        let disabled = item
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .is_some_and(|enabled| !enabled)
            || item
                .get("disabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
        if disabled {
            item.insert("disabled".into(), serde_json::Value::Bool(true));
        }
        item.remove("enabled");
    }
    serde_json::to_string(&value).map_err(|error| format!("MCP 配置序列化失败: {error}"))
}

fn validate_mcp_config(config: &str) -> Result<(), String> {
    let _ = normalize_mcp_config(config)?;
    Ok(())
}

fn read_mcp_config_file(path: &Path) -> Result<String, String> {
    let config =
        std::fs::read_to_string(path).map_err(|e| format!("读取 MCP 配置失败: {}", e.kind()))?;
    validate_mcp_config(&config)?;
    Ok(config)
}

pub(crate) fn managed_mcp_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUMI_MCP_CONFIG").map(PathBuf::from) {
        return Some(path);
    }
    if let Some(data) = crate::data_dir() {
        let managed = mcp_config_path(data);
        if managed.is_file() {
            return Some(managed);
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let managed = home.join(".rumi/mcp.json");
    if managed.is_file() {
        return Some(managed);
    }
    let legacy = home.join(".copilot/mcp-config.json");
    legacy.is_file().then_some(legacy)
}

fn normalize_devices(devices: Vec<String>) -> Vec<String> {
    let mut list: Vec<String> = devices
        .into_iter()
        .map(|raw| normalize_device(&raw))
        .filter(|label| !label.is_empty())
        .collect();
    list.sort();
    list.dedup();
    list
}

fn normalize_role(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in raw.trim().chars() {
        if c.is_control() || c == '/' {
            continue;
        }
        if c.is_whitespace() {
            if !out.is_empty() {
                dash = true;
            }
            continue;
        }
        if dash {
            out.push('-');
            dash = false;
        }
        out.push(c.to_ascii_lowercase());
        if out.len() >= 64 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

fn normalize_role_list(roles: Vec<String>) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for role in roles {
        let role = normalize_role(&role);
        if !role.is_empty() {
            unique.insert(role);
        }
    }
    unique.into_iter().collect()
}

fn normalize_roles(
    roles: BTreeMap<String, Vec<String>>,
    known_devices: &[String],
) -> BTreeMap<String, Vec<String>> {
    let known: BTreeSet<_> = known_devices.iter().cloned().collect();
    let mut out = BTreeMap::new();
    for (device, roles) in roles {
        let device = normalize_device(&device);
        if device.is_empty() || !known.contains(&device) {
            continue;
        }
        let roles = normalize_role_list(roles);
        if !roles.is_empty() {
            out.insert(device, roles);
        }
    }
    out
}

fn normalize_mcp_server_list(servers: Vec<String>) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for server in servers {
        let server = normalize_mcp_server(&server);
        if !server.is_empty() {
            unique.insert(server);
        }
    }
    unique.into_iter().collect()
}

fn normalize_mcp_servers(
    servers: BTreeMap<String, Vec<String>>,
    known_devices: &[String],
) -> BTreeMap<String, Vec<String>> {
    let known: BTreeSet<_> = known_devices.iter().cloned().collect();
    let mut out = BTreeMap::new();
    for (device, values) in servers {
        let device = normalize_device(&device);
        if device.is_empty() || !known.contains(&device) {
            continue;
        }
        let values = normalize_mcp_server_list(values);
        if !values.is_empty() {
            out.insert(device, values);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合并文件的 prefer_hub 节生效，含 fallback 链。
    #[test]
    fn preferred_hub_reads_config_section() {
        let dir = std::env::temp_dir().join(format!("rumi-hub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"prefer_hub":{"host":"10.1.2.3","port":8788,"token":"t","fallback":[{"host":"10.1.2.4"}]}}"#,
        )
        .expect("写配置");
        let hub = load_preferred_hub(&dir).expect("读到 prefer_hub 节");
        assert_eq!(hub.host.as_deref(), Some("10.1.2.3"));
        assert_eq!(hub.port, Some(8788));
        assert_eq!(hub.fallback.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-hub-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn primary_repo_matches_git_for_linked_and_relocated_worktrees() {
        let dir = temp_dir("primary-root").canonicalize().unwrap();
        let main = dir.join("main");
        let linked = dir.join("linked");
        let relocated = dir.join("relocated");
        let metadata = dir.join("metadata");
        let git = |cwd: &Path, args: &[&str]| {
            let result = run_capture(cwd, "git", args).unwrap();
            assert!(result.status.success(), "{:?}", result.stderr);
            String::from_utf8(result.stdout).unwrap()
        };
        git(&dir, &["init", "-q", main.to_str().unwrap()]);
        git(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        );
        git(&main, &["worktree", "add", "-qd", linked.to_str().unwrap()]);
        assert_eq!(
            primary_repo_and_common_dir(&linked).unwrap(),
            (main.clone(), Some(main.join(".git")))
        );

        git(
            &dir,
            &[
                "init",
                "-q",
                "--separate-git-dir",
                metadata.to_str().unwrap(),
                relocated.to_str().unwrap(),
            ],
        );
        let listing = git(&relocated, &["worktree", "list", "--porcelain"]);
        let expected = listing
            .lines()
            .next()
            .unwrap()
            .strip_prefix("worktree ")
            .unwrap();
        assert_eq!(
            primary_repo_and_common_dir(&relocated).unwrap(),
            (PathBuf::from(expected), None)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repository_discovery_prefers_the_executable_and_falls_back_to_cwd() {
        let dir = temp_dir("repo-discovery");
        let repo = dir.join("repo");
        let build = repo.join("target/release");
        let installed = dir.join("installed/bin");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());

        assert_eq!(
            resolve_update_repo(Some(&build.join("rumi")), &installed),
            repo.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_update_repo(Some(&installed.join("rumi")), &repo),
            repo
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn update_fast_forwards_only_to_the_fetched_commit() {
        let dir = temp_dir("pinned-update");
        let git = |args: &[&str]| {
            let output = run_capture(&dir, "git", args).unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Update Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let base = source_head_sha(&dir).unwrap();
        git(&["switch", "-c", "remote-history"]);
        git(&["commit", "--allow-empty", "-m", "fetched"]);
        let fetched = source_head_sha(&dir).unwrap();
        git(&["commit", "--allow-empty", "-m", "newer"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(checkout_fetched_main(&dir, &fetched).is_err());
        git(&["switch", "main"]);

        std::fs::write(dir.join("untracked"), "local change").unwrap();
        assert!(checkout_fetched_main(&dir, &fetched).is_err());
        assert_eq!(source_head_sha(&dir).unwrap(), base);
        std::fs::remove_file(dir.join("untracked")).unwrap();

        checkout_fetched_main(&dir, &fetched).unwrap();
        assert_eq!(source_head_sha(&dir).unwrap(), fetched);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rpc_prefers_configured_hub_and_never_uses_interactive_fallbacks() {
        let dir = temp_dir("rpc-preferred");
        let path = dir.join("prefer-hub.json");
        std::fs::write(dir.join("hub.token"), "local-token\n").unwrap();
        std::fs::write(
            &path,
            r#"{"host":"hub.example","token":" remote-token ","fallback":[{"host":"other.example"}]}"#,
        )
        .unwrap();
        let hub = rpc_target(&dir, "test").unwrap();
        assert_eq!(
            (hub.host.as_str(), hub.port),
            ("hub.example", DEFAULT_HUB_PORT)
        );
        assert_eq!(hub.token, "remote-token");

        std::fs::write(&path, r#"{"fallback":[{"host":"other.example"}]}"#).unwrap();
        let error = rpc_target(&dir, "test").unwrap_err();
        assert!(error.starts_with("未配置 Hub 地址"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rpc_falls_back_to_local_listener_and_keychain() {
        let dir = temp_dir("rpc-local");
        std::fs::write(
            dir.join("hub.json"),
            r#"{"pid":1,"exe":"rumi","build":"test","launch":{"host":"[::]","port":9999,"http_port":0}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("prefer-hub.json"), r#"{"port":7777,"token":" "}"#).unwrap();
        std::fs::write(dir.join("hub.token"), "legacy-token\n").unwrap();
        let hub = rpc_target(&dir, "test").unwrap();
        assert_eq!((hub.host.as_str(), hub.port), ("127.0.0.1", 9999));
        assert_eq!(hub.token, "legacy-token");

        std::fs::write(dir.join("rumi.key"), r#"{"hub_token":" merged-token "}"#).unwrap();
        assert_eq!(rpc_target(&dir, "test").unwrap().token, "merged-token");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 写回只换主地址：fallback 数组保留，权限 600。
    #[test]
    fn save_preferred_hub_keeps_fallback_and_is_private() {
        let dir = temp_dir("save");
        std::fs::write(
            dir.join("prefer-hub.json"),
            r#"{"host":"10.0.0.1","port":8787,"token":"old","fallback":[{"host":"10.0.0.9","port":8788}]}"#,
        )
        .expect("写旧配置");
        save_preferred_hub(&dir, "10.0.0.2", 9000, "new").expect("写回");
        let hub = load_preferred_hub(&dir).expect("回读");
        assert_eq!(hub.host.as_deref(), Some("10.0.0.2"));
        assert_eq!(hub.port, Some(9000));
        assert_eq!(hub.token.as_deref(), Some("new"));
        assert_eq!(hub.fallback.len(), 1, "fallback 链不丢");
        assert_eq!(hub.fallback[0].host.as_deref(), Some("10.0.0.9"));
        assert_eq!(hub.fallback[0].port, Some(8788));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("prefer-hub.json"))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "口令在文件里，必须 600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有旧文件时新建一份，字段齐 host/port/token/fallback。
    #[test]
    fn save_preferred_hub_creates_file() {
        let dir = temp_dir("create");
        save_preferred_hub(&dir, "127.0.0.1", 8787, "t").expect("写回");
        let raw = std::fs::read_to_string(dir.join("prefer-hub.json")).expect("读文件");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("合法 JSON");
        assert_eq!(value["host"], "127.0.0.1");
        assert_eq!(value["port"], 8787);
        assert_eq!(value["token"], "t");
        assert_eq!(value["fallback"], serde_json::json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 显式换主地址后候选链跟着重算：新址在链首，旧址作为 fallback 只出现一次。
    #[test]
    fn hub_candidates_recompute_from_new_base() {
        let dir = temp_dir("chain");
        std::fs::write(
            dir.join("prefer-hub.json"),
            r#"{"host":"10.0.0.1","port":8787,"token":"old","fallback":[{"host":"10.0.0.9","port":8788}]}"#,
        )
        .expect("写配置");
        let chain = hub_candidates(&dir, "10.0.0.2", 9000, "t");
        assert_eq!(chain[0].label(), "10.0.0.2:9000", "主地址始终在链首");
        assert_eq!(chain.len(), 2, "同址不重复打：{chain:?}");
        assert_eq!(chain[1].label(), "10.0.0.9:8788", "fallback 数组原样在链上");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// host 规则只有一套：`/hub` 的入参与 prefer-hub.json 同源。
    #[test]
    fn valid_hub_host_rejects_scheme_and_path() {
        assert!(valid_hub_host("127.0.0.1"));
        assert!(valid_hub_host("studio.local"));
        assert!(valid_hub_host("::1"));
        assert!(!valid_hub_host(""));
        assert!(!valid_hub_host("http://a"));
        assert!(!valid_hub_host("a/b"));
        assert!(!valid_hub_host(" host"));
    }
}
