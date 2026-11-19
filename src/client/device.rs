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

use crate::protocol::ClientKind;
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

/// Suffix for enter/leave lines. Empty when the client sent neither a label nor a kind,
/// so old rows stay `{name} 进入`.
pub fn presence_suffix(kind: ClientKind, device: &str) -> String {
    if device.is_empty() && kind == ClientKind::Unknown {
        String::new()
    } else {
        format!("（{}）", presence_label(kind, device))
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

pub(crate) fn normalize_home_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed.starts_with("~/") {
        return trimmed.to_string();
    }
    let Some(home) = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    else {
        return trimmed.to_string();
    };
    let path = Path::new(trimmed);
    if let Some(text) = tilde_for_home(path, &home) {
        return text;
    }
    if let (Ok(canon_path), Ok(canon_home)) =
        (std::fs::canonicalize(path), std::fs::canonicalize(&home))
    {
        if let Some(text) = tilde_for_home(&canon_path, &canon_home) {
            return text;
        }
    }
    trimmed.to_string()
}

fn tilde_for_home(path: &Path, home: &Path) -> Option<String> {
    let rest = path.strip_prefix(home).ok()?;
    Some(if rest.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", rest.display())
    })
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

const BUILD_COMMIT: &str = env!("RUMI_BUILD_COMMIT");

fn git_root_from_executable(executable: &Path) -> Option<PathBuf> {
    let mut directory = executable.parent()?;
    loop {
        let output = Command::new("git")
            .arg("-C")
            .arg(directory)
            .arg("rev-parse")
            .arg("--show-toplevel")
            .output()
            .ok()?;
        if output.status.success() {
            let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !root.is_empty() {
                return Some(PathBuf::from(root));
            }
        }
        directory = directory.parent()?;
    }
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
    snapshot.sha = short_sha(BUILD_COMMIT);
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
    !runtime.is_empty()
        && !target.is_empty()
        && (runtime.starts_with(target) || target.starts_with(runtime))
}

fn source_head_sha(cwd: &Path) -> Result<String, String> {
    let output = run_capture(cwd, "git", &["rev-parse", "--short=12", "HEAD"])?;
    if !output.status.success() {
        return Err(format!("读取源码提交失败：{}", output.status));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err("读取源码提交失败：HEAD 为空".into());
    }
    Ok(sha)
}

pub(crate) fn resolved_update_repo(cwd: &Path) -> PathBuf {
    let executable = std::env::current_exe().ok();
    let repo = resolve_update_repo(executable.as_deref(), cwd);
    primary_repo(&repo).unwrap_or(repo)
}

pub(crate) fn primary_repo(cwd: &Path) -> Result<PathBuf, String> {
    let output = run_capture(cwd, "git", &["worktree", "list", "--porcelain"])?;
    if !output.status.success() {
        return Err("无法确定主仓目录".into());
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or("无法确定主仓目录".into())
}

pub(crate) fn run_origin_update(
    cwd: &Path,
    target_sha: &str,
) -> Result<(UpdateSnapshot, String, PathBuf), String> {
    let repo = primary_repo(cwd)?;
    let branch = run_capture(&repo, "git", &["symbolic-ref", "--short", "HEAD"])?;
    if !branch.status.success() || String::from_utf8_lossy(&branch.stdout).trim() != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }
    let fetched = origin_main_sha(&repo)?;
    if fetched != target_sha {
        return Err("主线已变化，等待新 SHA 的 CI 结果".into());
    }
    let snapshot = apply_origin_update(&repo, target_sha);
    if snapshot.update_state == "failed" {
        return Err(snapshot.update_error);
    }
    Ok((snapshot, fetched, repo))
}

pub(crate) fn collect_runtime_processes(
    default_data: &Path,
) -> Result<Vec<RuntimeProcessInfo>, String> {
    let registered = crate::device_state::processes(default_data)?;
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
        let record = registered
            .iter()
            .find(|process| process.pid == pid && process.started_at == started_at);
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

fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(&['[', ']'][..])
        .to_ascii_lowercase();
    matches!(normalized.as_str(), "localhost" | "127.0.0.1" | "::1")
}

fn mark_built_pending_activation(snapshot: &mut UpdateSnapshot) {
    snapshot.update_state = "已构建，待显式启用".into();
    snapshot.update_error.clear();
}

fn finalize_post_build_snapshot(mut snapshot: UpdateSnapshot, target_sha: &str) -> UpdateSnapshot {
    if runtime_matches_target(&snapshot.sha, target_sha) {
        snapshot.update_state = "updated".into();
        snapshot.update_error.clear();
        return snapshot;
    }
    mark_built_pending_activation(&mut snapshot);
    snapshot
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

pub(crate) fn apply_origin_update(cwd: &Path, target_sha: &str) -> UpdateSnapshot {
    let mut snapshot = local_update_snapshot_at(cwd);
    if target_sha.is_empty() {
        snapshot.update_state = "failed".into();
        snapshot.update_error = "缺少目标 sha".into();
        return snapshot;
    }
    let source_before = match source_head_sha(cwd) {
        Ok(sha) => sha,
        Err(error) => {
            snapshot.update_state = "failed".into();
            snapshot.update_error = error;
            return snapshot;
        }
    };

    let dirty = run_capture(cwd, "git", &["status", "--porcelain"]);
    let Ok(dirty) = dirty else {
        snapshot.update_state = "failed".into();
        snapshot.update_error = "git status 失败".into();
        return snapshot;
    };
    if !dirty.status.success() {
        snapshot.update_state = "failed".into();
        snapshot.update_error = format!("git status 失败：{}", dirty.status);
        return snapshot;
    }
    if !String::from_utf8_lossy(&dirty.stdout).trim().is_empty() {
        snapshot.update_state = "failed".into();
        snapshot.update_error = "工作区不干净，跳过更新".into();
        return snapshot;
    }

    if !runtime_matches_target(&source_before, target_sha) {
        let pull = run_capture(cwd, "git", &["merge", "--ff-only", "origin/main"]);
        let Ok(pull) = pull else {
            snapshot.update_state = "failed".into();
            snapshot.update_error = "git merge --ff-only 失败".into();
            return snapshot;
        };
        if !pull.status.success() {
            snapshot.update_state = "failed".into();
            snapshot.update_error = format!("git merge --ff-only 失败：{}", pull.status);
            return snapshot;
        }

        let source_after = match source_head_sha(cwd) {
            Ok(sha) => sha,
            Err(error) => {
                snapshot.update_state = "failed".into();
                snapshot.update_error = error;
                return snapshot;
            }
        };
        if !runtime_matches_target(&source_after, target_sha) {
            snapshot.update_state = "failed".into();
            snapshot.update_error = format!(
                "更新后源码提交不匹配：期望 {target_sha}，实际 {}",
                short_sha(&source_after)
            );
            return snapshot;
        }
    }

    let build = run_capture(cwd, "cargo", &["build", "--release"]);
    let Ok(build) = build else {
        snapshot.update_state = "failed".into();
        snapshot.update_error = "cargo build --release 失败".into();
        return snapshot;
    };
    if !build.status.success() {
        snapshot.update_state = "failed".into();
        snapshot.update_error = format!("cargo build --release 失败：{}", build.status);
        return snapshot;
    }

    finalize_post_build_snapshot(local_update_snapshot_at(cwd), target_sha)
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreferredHub {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub token: Option<String>,
}

pub(crate) fn load_preferred_hub(data: &Path) -> Result<PreferredHub, String> {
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
            "{} 无效（行 {}，列 {}）：仅支持 host/token 字符串、port 整数（1-65535）",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    if let Some(host) = &mut hub.host {
        *host = host.trim().to_string();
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
        if !is_ip && !is_hostname {
            return Err(format!(
                "{} 的 host 无效：须为主机名或 IP，不含协议、端口或路径",
                path.display()
            ));
        }
    }
    if hub.port == Some(0) {
        return Err(format!("{} 的 port 须为 1-65535", path.display()));
    }
    Ok(hub)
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
        synced_ms: crate::protocol::now_ms(),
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

pub(crate) fn device_has_role(data: &Path, device: &str, role: &str) -> bool {
    let role = normalize_role(role);
    if role.is_empty() {
        return false;
    }
    device_roles(data, device)
        .iter()
        .any(|current| current == &role)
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
    linked.synced_ms = crate::protocol::now_ms();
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

pub(crate) fn set_device_mcp_servers(
    data: &Path,
    device: &str,
    servers: Vec<String>,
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
    let servers = normalize_mcp_server_list(servers);
    if servers.is_empty() {
        linked.mcp_servers.remove(&device);
    } else {
        linked.mcp_servers.insert(device.clone(), servers);
    }
    linked.roles = normalize_roles(std::mem::take(&mut linked.roles), &linked.devices);
    linked.mcp_servers =
        normalize_mcp_servers(std::mem::take(&mut linked.mcp_servers), &linked.devices);
    linked.synced_ms = crate::protocol::now_ms();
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
    let source = std::env::var_os("COPILOT_MCP_CONFIG")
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
    if target.is_file() {
        return read_mcp_config_file(&target).map(Some);
    }
    Ok(None)
}

pub(crate) fn save_mcp_config(data: &Path, config: &str) -> Result<(), String> {
    validate_mcp_config(config)?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建 MCP 配置目录失败: {e}"))?;
    let path = mcp_config_path(data);
    let tmp = data.join("mcp.json.tmp");
    std::fs::write(&tmp, config).map_err(|e| format!("写入 MCP 配置失败: {e}"))?;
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

pub(crate) fn apply_mcp_config(data: &Path, config: Option<&str>) -> Result<(), String> {
    match config {
        Some(config) => save_mcp_config(data, config),
        None => {
            let path = mcp_config_path(data);
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("清理 MCP 配置失败: {error}")),
            }
        }
    }
}

fn read_mcp_config_file(path: &Path) -> Result<String, String> {
    let config =
        std::fs::read_to_string(path).map_err(|e| format!("读取 MCP 配置失败: {}", e.kind()))?;
    validate_mcp_config(&config)?;
    Ok(config)
}

fn validate_mcp_config(config: &str) -> Result<(), String> {
    if config.len() > 1024 * 1024 {
        return Err("MCP 配置超过 1 MiB 限制".into());
    }
    let value: serde_json::Value =
        serde_json::from_str(config).map_err(|_| "MCP 配置 JSON 不合法".to_string())?;
    let Some(object) = value.as_object() else {
        return Err("MCP 配置必须是 JSON 对象".into());
    };
    if !object
        .get("mcpServers")
        .or_else(|| object.get("servers"))
        .is_some_and(serde_json::Value::is_object)
    {
        return Err("MCP 配置缺少 mcpServers/servers 对象".into());
    }
    Ok(())
}

pub(crate) fn managed_mcp_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("COPILOT_MCP_CONFIG").map(PathBuf::from) {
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
    use std::process::Stdio;

    #[test]
    fn preferred_hub_rejects_invalid_fields_without_echoing_secrets() {
        let dir = crate::test_util::scratch();
        for config in [
            r#"{"host":""}"#,
            r#"{"host":"https://pool.example.invalid"}"#,
            r#"{"host":"pool.example.invalid:18787"}"#,
            r#"{"host":"pool example.invalid"}"#,
            r#"{"host":42}"#,
            r#"{"port":0}"#,
            r#"{"port":65536}"#,
            r#"{"port":-1}"#,
            r#"{"port":"18787"}"#,
            r#"{"token":42}"#,
            r#"{"unknown":"fictional-secret"}"#,
            r#"{"port":"fictional-secret"}"#,
            r#"{"host":"fictional-secret/invalid"}"#,
            r#"{"token":["fictional-secret"]}"#,
            "{",
        ] {
            std::fs::write(dir.join("prefer-hub.json"), config).unwrap();
            let err = load_preferred_hub(&dir).err().expect(config);
            assert!(err.contains("prefer-hub.json"), "{err}");
            assert!(
                err.contains("host") || err.contains("port") || err.contains("token"),
                "{err}"
            );
            assert!(!err.contains("fictional-secret"), "{err}");
        }
        std::fs::remove_file(dir.join("prefer-hub.json")).unwrap();
        std::fs::create_dir(dir.join("prefer-hub.json")).unwrap();
        assert!(load_preferred_hub(&dir).err().unwrap().contains("读取"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preferred_hub_accepts_normalized_dns_and_ip_hosts() {
        let dir = crate::test_util::scratch();
        for host in [
            " pool.example.invalid ",
            "pool.example.invalid.",
            "2001:db8::1",
            "192.0.2.1",
        ] {
            std::fs::write(
                dir.join("prefer-hub.json"),
                serde_json::json!({"host": host, "token": " fictional-token "}).to_string(),
            )
            .unwrap();
            let hub = load_preferred_hub(&dir).unwrap();
            assert_eq!(hub.host.as_deref(), Some(host.trim()));
            assert_eq!(hub.token.as_deref(), Some(" fictional-token "));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalize_keeps_a_short_readable_label() {
        assert_eq!(normalize_device("  MacBook   Pro "), "MacBook Pro");
        assert_eq!(normalize_device("Pixel/8"), "Pixel8");
        assert_eq!(normalize_device("a\nb"), "ab");
        assert!(normalize_device("   ").is_empty());
        assert_eq!(normalize_device(&"机".repeat(40)).chars().count(), 32);
    }

    #[test]
    fn normalize_home_path_rewrites_home_prefix_to_tilde() {
        let home = PathBuf::from(std::env::var("HOME").expect("HOME"));
        let root = home.join(format!(
            "rumi-home-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        let rel = root
            .strip_prefix(&home)
            .unwrap()
            .join("repo")
            .display()
            .to_string();
        let under_home = home.join(&rel);
        std::fs::create_dir_all(&under_home).unwrap();
        assert_eq!(
            normalize_home_path(&under_home.display().to_string()),
            format!("~/{rel}")
        );
        assert_eq!(normalize_home_path("~/already"), "~/already");
        assert_eq!(
            normalize_home_path("/tmp/rumi-outside-home"),
            "/tmp/rumi-outside-home"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn suffix_is_empty_only_for_legacy_joins() {
        assert!(presence_suffix(ClientKind::Unknown, "").is_empty());
        assert_eq!(
            presence_suffix(ClientKind::Desktop, "MacBook"),
            "（桌面 · MacBook）"
        );
        assert_eq!(presence_suffix(ClientKind::Phone, ""), "（手机）");
        assert_eq!(
            presence_suffix(ClientKind::Unknown, "Fold"),
            "（未知 · Fold）"
        );
    }

    #[test]
    fn stable_device_reuses_the_file() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-device-{}-{}",
            std::process::id(),
            normalize_device("x")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("device"), "Pixel\n").unwrap();
        assert_eq!(stable_device(&dir), "Pixel");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_config_is_copied_into_data_and_rejects_non_mcp_json() {
        let dir = crate::test_util::scratch();
        let config = r#"{"mcpServers":{"fictional":{"url":"https://example.invalid"}}}"#;
        save_mcp_config(&dir, config).unwrap();
        assert_eq!(
            std::fs::read_to_string(mcp_config_path(&dir)).unwrap(),
            config
        );
        assert_eq!(
            save_mcp_config(&dir, r#"{"notMcp":{}}"#).unwrap_err(),
            "MCP 配置缺少 mcpServers/servers 对象"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn linked_devices_roundtrip_keeps_unique_labels() {
        let dir = std::env::temp_dir().join(format!("rumi-linked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let count = save_linked_devices(
            &dir,
            vec![
                " Mac Studio ".into(),
                "Mac Studio".into(),
                "SMC/20502".into(),
            ],
        )
        .unwrap();
        assert_eq!(count, 2);
        let saved = load_linked_devices(&dir);
        assert_eq!(saved.devices, vec!["Mac Studio", "SMC20502"]);
        assert!(saved.roles.is_empty());
        assert!(saved.mcp_servers.is_empty());
        assert_eq!(linked_device_count(&dir), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_devices_roles_roundtrip_and_legacy_compat() {
        let dir = std::env::temp_dir().join(format!("rumi-linked-roles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("linked-devices.json"),
            r#"{"synced_ms":1,"devices":[" Mac Studio ","SMC20502"]}"#,
        )
        .unwrap();
        let legacy = load_linked_devices(&dir);
        assert_eq!(legacy.devices, vec!["Mac Studio", "SMC20502"]);
        assert!(legacy.roles.is_empty());
        assert!(legacy.mcp_servers.is_empty());
        set_device_roles(
            &dir,
            "Mac Studio",
            vec!["  rumi-dev ".into(), "Read Only".into()],
        )
        .unwrap();
        assert_eq!(
            device_roles(&dir, "Mac Studio"),
            vec!["read-only".to_string(), "rumi-dev".to_string()]
        );
        assert!(device_has_role(&dir, "Mac Studio", "RUMI-DEV"));
        let _ = save_linked_devices(&dir, vec!["SMC20502".into(), "Mac Studio".into()]);
        assert!(device_has_role(&dir, "Mac Studio", "rumi-dev"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_devices_mcp_catalog_is_sanitized_and_server_only() {
        let dir = std::env::temp_dir().join(format!("rumi-linked-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        save_linked_devices(&dir, vec!["briefguodeMac-Studio".into(), "SMC20567".into()]).unwrap();
        set_device_mcp_servers(
            &dir,
            "briefguodeMac-Studio",
            vec![" Max-Bridge ".into(), "AIDE Session".into()],
        )
        .unwrap();
        assert!(device_has_mcp_server(
            &dir,
            "briefguodeMac-Studio",
            "max-bridge"
        ));
        assert_eq!(
            device_mcp_servers(&dir, "briefguodeMac-Studio"),
            vec!["aide-session".to_string(), "max-bridge".to_string()]
        );
        assert_eq!(
            devices_with_mcp_server(&dir, "MAX-BRIDGE"),
            vec!["briefguodeMac-Studio".to_string()]
        );
        let raw = std::fs::read_to_string(dir.join("linked-devices.json")).unwrap();
        assert!(!raw.contains("headers"));
        assert!(!raw.contains("token"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git_ok(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn update_snapshot_finds_repository_from_executable_outside_cwd() {
        let base = crate::test_util::scratch();
        let repository = base.join("fictional-repository");
        let executable = repository.join("target/bin/fictional-client");
        let cwd = base.join("fictional-working-directory");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(&executable, "").unwrap();
        git_ok(&base, &["init", repository.to_str().unwrap()]);

        assert_eq!(
            resolve_update_repo(Some(&executable), &cwd),
            repository.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_update_repo(Some(&cwd.join("fictional-client")), &cwd),
            cwd
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn update_skips_dirty_worktree_and_reports_failure_on_new_sha() {
        let base = crate::test_util::scratch();
        let origin = base.join("origin.git");
        let seed = base.join("seed");
        let work = base.join("work");
        let other = base.join("other");

        git_ok(&base, &["init", "--bare", origin.to_str().unwrap()]);
        git_ok(&base, &["init", seed.to_str().unwrap()]);
        git_ok(&seed, &["config", "user.name", "rumi-test"]);
        git_ok(&seed, &["config", "user.email", "rumi@test.invalid"]);
        git_ok(&seed, &["checkout", "-b", "main"]);
        std::fs::write(seed.join("readme.txt"), "v1\n").unwrap();
        git_ok(&seed, &["add", "."]);
        git_ok(&seed, &["commit", "-m", "init"]);
        git_ok(
            &seed,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_ok(&seed, &["push", "-u", "origin", "main"]);

        git_ok(
            &base,
            &[
                "clone",
                "-b",
                "main",
                origin.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        git_ok(
            &base,
            &[
                "clone",
                "-b",
                "main",
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        git_ok(&other, &["config", "user.name", "rumi-test"]);
        git_ok(&other, &["config", "user.email", "rumi@test.invalid"]);
        std::fs::write(other.join("readme.txt"), "v2\n").unwrap();
        git_ok(&other, &["add", "."]);
        git_ok(&other, &["commit", "-m", "advance"]);
        git_ok(&other, &["push", "origin", "main"]);

        let before = local_update_snapshot_at(&work).sha;
        std::fs::write(work.join("dirty.txt"), "local-dirty\n").unwrap();
        let current = source_head_sha(&work).unwrap();
        let same_head = apply_origin_update(&work, &current);
        assert_eq!(same_head.update_state, "failed");
        assert!(same_head.update_error.contains("工作区不干净"));
        let target = origin_main_sha(&work).unwrap();
        let updated = apply_origin_update(&work, &target);
        assert_eq!(updated.update_state, "failed");
        assert!(updated.update_error.contains("工作区不干净"), "{updated:?}");
        assert_eq!(local_update_snapshot_at(&work).sha, before);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn head_advance_does_not_change_runtime_version_snapshot() {
        let base = crate::test_util::scratch();
        let repo = base.join("fictional-repository");
        git_ok(&base, &["init", repo.to_str().unwrap()]);
        git_ok(&repo, &["config", "user.name", "rumi-test"]);
        git_ok(&repo, &["config", "user.email", "rumi@test.invalid"]);
        std::fs::write(repo.join("readme.txt"), "v1\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-m", "init"]);
        let running = local_update_snapshot_at(&repo).sha;
        std::fs::write(repo.join("readme.txt"), "v2\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-m", "advance"]);
        assert_eq!(local_update_snapshot_at(&repo).sha, running);
        assert_eq!(running, short_sha(BUILD_COMMIT));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn post_build_reports_pending_when_runtime_process_is_old() {
        let snapshot = UpdateSnapshot {
            sha: "abc1234".into(),
            update_state: "idle".into(),
            update_error: String::new(),
        };
        let updated = finalize_post_build_snapshot(snapshot, "def567890abc");
        assert_eq!(updated.update_state, "已构建，待显式启用");
        assert!(updated.update_error.is_empty());
    }

    #[test]
    fn post_build_reports_updated_when_runtime_matches_target() {
        let snapshot = UpdateSnapshot {
            sha: "abc1234".into(),
            update_state: "idle".into(),
            update_error: "old".into(),
        };
        let updated = finalize_post_build_snapshot(snapshot, "abc123456789");
        assert_eq!(updated.update_state, "updated");
        assert!(updated.update_error.is_empty());
    }

    #[test]
    fn extract_build_commit_reads_version_suffix() {
        assert_eq!(
            extract_build_commit("rumi 0.1.1.abcdef012345"),
            Some("abcdef012345".into())
        );
        assert_eq!(extract_build_commit("rumi 0.1.1"), None);
    }

    #[test]
    fn runner_official_hub_requires_non_loopback_host() {
        let data = crate::test_util::scratch();
        std::fs::write(
            data.join("prefer-hub.json"),
            r#"{"host":"pool.example.invalid"}"#,
        )
        .unwrap();
        assert!(runner_targets_official_hub(
            "rumi runner --name owner",
            &data
        ));
        assert!(!runner_targets_official_hub(
            "rumi runner --name owner --host 127.0.0.1",
            &data
        ));
        std::fs::remove_dir_all(data).unwrap();
    }
}
