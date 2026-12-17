//! Tailscale CLI adapter for device discovery and connectivity.

use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, BufReader, ErrorKind, Read},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::process_util::clip_output;

fn run_status() -> Result<Value, String> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .map_err(|e| format!("[tailscale_status_failed] 执行 tailscale status 失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .status
            .code()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "signal".to_string());
        return Err(format!(
            "[tailscale_status_failed] tailscale status 失败 (exit={code}): {stderr}"
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("[target_resolution_failed] tailscale status JSON 解析失败: {e}"))
}

fn run_ssh(target: &str, command: &str) -> Result<Value, String> {
    run_ssh_bounded(target, command, None)
}

/// 远端命令执行（`rumi_reach ssh`）：必须带硬超时，超时杀进程并按失败回报。
pub(crate) fn ssh_exec(target: &str, command: &str, timeout: Duration) -> Result<Value, String> {
    run_ssh_bounded(target, command, Some(timeout))
}

fn run_ssh_bounded(
    target: &str,
    command: &str,
    timeout: Option<Duration>,
) -> Result<Value, String> {
    let destination = resolve_destination(target)?;
    let (mut output, mut timed_out) = execute_ssh(&mut ssh_command(&destination, command), timeout)
        .map_err(|e| format!("[ssh_failed] 执行 tailscale ssh 失败: {e}"))?;
    // tailscale ssh 强制校验协调服务器通告的 host key；目标没开 Tailscale SSH 就没有
    // 可校验的 key，只能回落普通 ssh（首次连接按 accept-new 记账）。
    if !timed_out && output.status.code() == Some(255) && host_key_unknown(&output.stderr) {
        (output, timed_out) =
            execute_ssh(&mut plain_ssh_command(&destination, command, timeout), timeout)
                .map_err(|e| format!("[ssh_failed] 执行普通 ssh 失败: {e}"))?;
    }
    if timed_out {
        return Err(format!(
            "[ssh_timeout] 远端命令超过 {}s 未结束，已终止：{destination}",
            timeout.unwrap_or_default().as_secs()
        ));
    }
    ssh_result(&destination, output)
}

pub(crate) fn reach_probe(target: &str) -> Result<Value, String> {
    let result = run_ssh(target, "true")?;
    Ok(json!({
        "target": result["target"],
        "exit_code": result["exit_code"],
        "stdout": result["stdout"],
        "stderr": result["stderr"]
    }))
}

pub(crate) fn resolve_destination(target: &str) -> Result<String, String> {
    let (explicit_user, host) = parse_target(target)?;
    let status = run_status()?;
    let peer = resolve_peer(&status, host)?;
    let data = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".rumi"));
    let user = resolve_user(explicit_user, peer, data.as_deref())?;
    Ok(format!("{user}@{}", peer_address(peer)?))
}

fn parse_target(target: &str) -> Result<(Option<&str>, &str), String> {
    let (user, host) = match target.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, target),
    };
    if host.is_empty()
        || host.starts_with('-')
        || host.contains('@')
        || host.chars().any(char::is_control)
        || user.is_some_and(|user| !valid_user(user))
    {
        return Err(
            "[target_resolution_failed] 目标格式无效；请用 user@host、user@MagicDNS 或 user@IP"
                .into(),
        );
    }
    Ok((user, host))
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && !user.contains('@')
        && !user.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn normalize_host(host: &str) -> String {
    let host = host.trim_end_matches('.').to_lowercase();
    host.strip_suffix(".local").unwrap_or(&host).to_string()
}

fn peer_names(peer: &Value) -> impl Iterator<Item = &str> {
    ["HostName", "DNSName"]
        .into_iter()
        .filter_map(|field| peer.get(field).and_then(Value::as_str))
        .filter(|name| !name.is_empty())
}

fn peer_ips(peer: &Value) -> impl Iterator<Item = &str> {
    peer.get("TailscaleIPs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn resolve_peer<'a>(status: &'a Value, host: &str) -> Result<&'a Value, String> {
    let peers = status
        .get("Peer")
        .and_then(Value::as_object)
        .ok_or("[target_resolution_failed] tailscale status 缺少有效 Peer 列表")?;
    let query = normalize_host(host);
    let ip = host.parse::<IpAddr>().ok();
    let matches: Vec<&Value> = peers
        .values()
        .filter(|peer| {
            if let Some(ip) = ip {
                peer_ips(peer).any(|address| address.parse::<IpAddr>() == Ok(ip))
            } else {
                !query.is_empty()
                    && peer_names(peer).any(|name| normalize_host(name).starts_with(&query))
            }
        })
        .collect();
    match matches.as_slice() {
        [peer] => Ok(peer),
        _ => {
            let (category, message, candidates) = if matches.is_empty() {
                (
                    "target_resolution_failed",
                    "目标解析失败",
                    peers.values().collect::<Vec<_>>(),
                )
            } else {
                ("target_ambiguous", "候选不唯一", matches)
            };
            let mut candidates: Vec<Value> = candidates.into_iter().map(node_summary).collect();
            candidates.sort_by_key(Value::to_string);
            Err(format!(
                "[{category}] {message}: {host}；候选: {}；请提供唯一的完整 MagicDNS 或 Tailscale IP",
                Value::Array(candidates)
            ))
        }
    }
}

fn peer_address(peer: &Value) -> Result<String, String> {
    if let Some(ip) = peer_ips(peer).find_map(|ip| ip.parse::<IpAddr>().ok()) {
        return Ok(ip.to_string());
    }
    peer.get("DNSName")
        .and_then(Value::as_str)
        .map(|name| name.trim_end_matches('.'))
        .filter(|name| !name.is_empty() && !name.starts_with('-'))
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "[target_resolution_failed] 匹配的 Peer 没有有效 Tailscale IP 或 MagicDNS；候选: {}",
                node_summary(peer)
            )
        })
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshConfig {
    #[serde(default)]
    ssh_users: BTreeMap<String, String>,
}

fn load_ssh_config(data: &Path) -> Result<(SshConfig, PathBuf), String> {
    let mut path = data.join("runtime/config/tailscale.json");
    let bytes = std::fs::read(&path).or_else(|error| {
        if error.kind() == ErrorKind::NotFound {
            path = data.join("tailscale.json");
            std::fs::read(&path)
        } else {
            Err(error)
        }
    });
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((SshConfig::default(), path)),
        Err(e) => return Err(format!("[config_error] 无法读取 {}: {e}", path.display())),
    };
    let config = serde_json::from_slice(&bytes)
        .map_err(|e| format!("[config_error] {} 格式错误: {e}", path.display()))?;
    Ok((config, path))
}

fn resolve_user(
    explicit: Option<&str>,
    peer: &Value,
    data: Option<&Path>,
) -> Result<String, String> {
    if let Some(user) = explicit {
        return Ok(user.to_string());
    }
    if let Some(data) = data {
        let (config, path) = load_ssh_config(data)?;
        let mut users = Vec::new();
        for (host, user) in &config.ssh_users {
            let host_ip = host.parse::<IpAddr>().ok();
            let matches = peer_names(peer).any(|name| normalize_host(name) == normalize_host(host))
                || host_ip.is_some_and(|host_ip| {
                    peer_ips(peer).any(|ip| ip.parse::<IpAddr>() == Ok(host_ip))
                });
            if matches {
                if !valid_user(user) {
                    return Err(format!(
                        "[config_error] {} 的 ssh_users 用户名无效: {host}",
                        path.display()
                    ));
                }
                users.push(user.as_str());
            }
        }
        users.sort_unstable();
        users.dedup();
        match users.as_slice() {
            [user] => return Ok((*user).to_string()),
            [] => {}
            _ => {
                return Err(format!(
                    "[config_error] {} 中同一 Peer 的 SSH 用户配置冲突；请统一或显式使用 user@host",
                    path.display()
                ))
            }
        }
    }
    Err("[ssh_user_required] 未指定 SSH 用户；请使用 user@host、user@MagicDNS 或 user@IP，或在 ~/.rumi/runtime/config/tailscale.json 的 ssh_users 中配置该 Peer；不会尝试本机用户名".into())
}

fn ssh_command(target: &str, command: &str) -> Command {
    let mut process = Command::new("tailscale");
    // OpenSSH joins remote arguments with spaces; preserve the sh -lc argument.
    let quoted = format!("'{}'", command.replace('\'', "'\\''"));
    process.args(["ssh", target, "sh", "-lc", &quoted]);
    process
}

/// 目标没开 Tailscale SSH 时，协调服务器没有 host key 可供 `tailscale ssh` 校验。
fn host_key_unknown(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    text.contains("host key verification failed")
        || (text.contains("host key is known") && text.contains("strict checking"))
}

/// 普通 ssh 回落：不写交互提示，首次连接记录 host key。
fn plain_ssh_command(destination: &str, command: &str, timeout: Option<Duration>) -> Command {
    let quoted = format!("'{}'", command.replace('\'', "'\\''"));
    let connect = timeout
        .map(|limit| limit.as_secs().clamp(1, 15))
        .unwrap_or(10);
    let mut process = Command::new("ssh");
    process.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        &format!("ConnectTimeout={connect}"),
        destination,
        "sh",
        "-lc",
        &quoted,
    ]);
    process
}

fn execute_ssh(process: &mut Command, timeout: Option<Duration>) -> io::Result<(Output, bool)> {
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr"));
    let start = Instant::now();
    std::thread::scope(|scope| {
        let stdout_reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        // stderr 单独读：check 横幅先于 SSH 退出到达，不能把链接藏进等待里。
        let (check_tx, check_rx) = mpsc::channel::<()>();
        let stderr_reader = scope.spawn(move || -> io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            let mut checked = false;
            loop {
                let mut line = Vec::new();
                if stderr.read_until(b'\n', &mut line)? == 0 {
                    return Ok(bytes);
                }
                let has_url = line
                    .windows(b"https://".len())
                    .any(|part| part.eq_ignore_ascii_case(b"https://"));
                bytes.extend(line);
                if !checked
                    && has_url
                    && ssh_error_category(&String::from_utf8_lossy(&bytes)).0
                        == "tailscale_check_required"
                {
                    checked = true;
                    let _ = check_tx.send(());
                }
            }
        });
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if check_rx.try_recv().is_ok() {
                let _ = child.kill();
            }
            if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                timed_out = true;
                let _ = child.kill();
            }
            thread::sleep(Duration::from_millis(50));
        };
        let stdout = stdout_reader
            .join()
            .map_err(|_| io::Error::other("SSH stdout reader panicked"))?;
        let stderr = stderr_reader
            .join()
            .map_err(|_| io::Error::other("SSH stderr reader panicked"))?;
        Ok((
            Output {
                status,
                stdout: stdout?,
                stderr: stderr?,
            },
            timed_out,
        ))
    })
}

fn ssh_error_category(stderr: &str) -> (&'static str, &'static str) {
    let text = stderr.to_lowercase();
    if text.contains("https://login.tailscale.com/")
        || (text.contains("https://")
            && ["check", "authenticate", "authorization", "reauth"]
                .iter()
                .any(|marker| text.contains(marker)))
    {
        (
            "tailscale_check_required",
            "需要 Tailscale check 授权；请在浏览器打开 stderr 中的原始链接完成一次授权后重试",
        )
    } else if [
        "permission denied",
        "access denied",
        "not allowed",
        "not permitted",
        "does not permit",
        "no ssh policy",
        "failed to evaluate ssh policy",
        "failed to evaluate tailnet policy",
        "failed to look up local user",
        "rejected",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        (
            "ssh_user_denied",
            "用户被 SSH 策略或认证拒绝；请核对显式用户与目标机的 Tailscale SSH 策略，不会换用户重试",
        )
    } else if [
        "timed out",
        "timeout",
        "no route",
        "unreachable",
        "network is down",
        "connection refused",
        "connection reset",
        "could not resolve",
        "no such host",
        "failed to connect",
        "offline",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        (
            "network_unreachable",
            "网络不通；请检查 Peer 在线状态与 tailnet 连通性",
        )
    } else {
        ("ssh_failed", "SSH 或远程命令执行失败")
    }
}

fn ssh_result(target: &str, output: Output) -> Result<Value, String> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (category, message) = ssh_error_category(&stderr);
    if !output.status.success() || category == "tailscale_check_required" {
        let stdout = clip_output(&output.stdout, 4000);
        let (category, message) =
            if output.status.code() == Some(255) || category == "tailscale_check_required" {
                (category, message)
            } else {
                ("ssh_failed", "SSH 或远程命令执行失败")
            };
        let code = output
            .status
            .code()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "signal".to_string());
        return Err(format!(
            "[{category}] {message}；target={target} (exit={code}); stderr: {stderr}; stdout: {stdout}"
        ));
    }
    Ok(json!({
        "target": target,
        "stdout": clip_output(&output.stdout, 12000),
        "stderr": clip_output(&output.stderr, 4000),
        "exit_code": output.status.code()
    }))
}

/// Peer 表的一行快照：`/hub` 的「仅发现」段与候选链比对都读这一份，不重跑解析。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerNode {
    /// Peer 表的键（节点稳定 ID）：名字字段全空时兜底显示，保证不留空。
    pub(crate) key: String,
    pub(crate) host: String,
    pub(crate) dns_name: String,
    pub(crate) online: bool,
    pub(crate) ips: Vec<String>,
}

impl PeerNode {
    fn from_summary(key: String, node: Value) -> Self {
        let text = |field: &str| {
            node.get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let ips = node
            .get("tailscale_ips")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        PeerNode {
            key,
            host: text("host"),
            dns_name: text("dns_name"),
            online: node.get("online").and_then(Value::as_bool).unwrap_or(false),
            ips,
        }
    }

    /// 显示名：HostName → DNSName（去结尾点）→ 首个 Tailscale IP，都不留空、不写「—」。
    pub(crate) fn display_name(&self) -> String {
        let dns = self.dns_name.trim().trim_end_matches('.');
        for name in [self.host.trim(), dns, self.primary_ip().unwrap_or_default()] {
            if !name.is_empty() && name != "-" {
                return name.to_string();
            }
        }
        self.key.clone()
    }

    /// 探测地址：先用 Tailscale IP（不依赖 MagicDNS 解析），再 DNSName，最后 HostName。
    pub(crate) fn probe_host(&self) -> Option<&str> {
        if let Some(ip) = self.primary_ip() {
            return Some(ip);
        }
        [self.dns_name.trim().trim_end_matches('.'), self.host.trim()]
            .into_iter()
            .find(|name| !name.is_empty())
    }

    pub(crate) fn primary_ip(&self) -> Option<&str> {
        self.ips
            .iter()
            .map(String::as_str)
            .find(|ip| ip.parse::<IpAddr>().is_ok())
    }

    /// 候选链上的 host 是否就是这台节点：主机名、MagicDNS（含首段）或 Tailscale IP 任一命中。
    pub(crate) fn matches(&self, host: &str) -> bool {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return self
                .ips
                .iter()
                .any(|known| known.parse::<IpAddr>() == Ok(ip));
        }
        let query = normalize_host(host);
        if query.is_empty() {
            return false;
        }
        let dns = normalize_host(&self.dns_name);
        let dns_leaf = dns.split('.').next().unwrap_or_default();
        normalize_host(&self.host) == query || dns == query || dns_leaf == query
    }
}

/// 只读快照：Peer 表里的节点（HostName／DNSName／Online／TailscaleIPs）。
/// `run_status` 保持私有：外面只拿快照，不直接碰原始 JSON。
pub(crate) fn peer_nodes() -> Result<Vec<PeerNode>, String> {
    let status = run_status()?;
    let peers = status
        .get("Peer")
        .and_then(Value::as_object)
        .ok_or("[target_resolution_failed] tailscale status 缺少有效 Peer 列表")?;
    Ok(peers
        .iter()
        .map(|(key, peer)| PeerNode::from_summary(key.clone(), node_summary(peer)))
        .collect())
}

fn node_summary(node: &Value) -> Value {
    json!({
        "host": node.get("HostName").and_then(Value::as_str).unwrap_or(""),
        "dns_name": node.get("DNSName").and_then(Value::as_str).unwrap_or(""),
        "online": node.get("Online").and_then(Value::as_bool).unwrap_or(false),
        "os": node.get("OS").and_then(Value::as_str).unwrap_or(""),
        "user": node.get("User").and_then(Value::as_str).unwrap_or(""),
        "tailscale_ips": node.get("TailscaleIPs").cloned().unwrap_or_else(|| json!([])),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_config_prefers_relocated_file_without_masking_invalid_json() {
        let data = std::env::temp_dir().join(format!("rumi-ssh-{}", rumi_core::protocol::nid()));
        let dir = data.join("runtime/config");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = data.join("tailscale.json");
        let current = dir.join("tailscale.json");
        assert!(load_ssh_config(&data).unwrap().0.ssh_users.is_empty());
        std::fs::write(&legacy, r#"{"ssh_users":{"device":"olduser"}}"#).unwrap();
        assert_eq!(
            load_ssh_config(&data).unwrap().0.ssh_users["device"],
            "olduser"
        );
        std::fs::write(&current, r#"{"ssh_users":{"device":"newuser"}}"#).unwrap();
        assert_eq!(
            load_ssh_config(&data).unwrap().0.ssh_users["device"],
            "newuser"
        );
        std::fs::write(&current, b"{").unwrap();
        assert!(load_ssh_config(&data)
            .unwrap_err()
            .contains(current.to_string_lossy().as_ref()));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// `tailscale ssh` 的 host key 严格校验失败才回落普通 ssh。
    #[test]
    fn host_key_failure_triggers_plain_ssh_fallback() {
        assert!(host_key_unknown(
            b"No ED25519 host key is known for mac-studio.tail.ts.net. and you have requested strict checking.\nHost key verification failed.\n"
        ));
        assert!(host_key_unknown(b"Host key verification failed."));
        assert!(!host_key_unknown(b"Permission denied (publickey)."));
        assert!(!host_key_unknown(b"Connection timed out"));

        let command = plain_ssh_command(
            "briefguo@100.83.197.97",
            "true",
            Some(Duration::from_secs(60)),
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ConnectTimeout=15",
                "briefguo@100.83.197.97",
                "sh",
                "-lc",
                "'true'",
            ]
        );
        let quick = plain_ssh_command("user@host", "true", None);
        assert!(quick
            .get_args()
            .any(|arg| arg == "ConnectTimeout=10"));
    }

    fn peer(host: &str, dns: &str, online: bool, ips: &[&str]) -> PeerNode {
        let raw = json!({
            "HostName": host,
            "DNSName": dns,
            "Online": online,
            "TailscaleIPs": ips,
        });
        PeerNode::from_summary("nodekey".into(), node_summary(&raw))
    }

    /// 快照与 node_summary 同源：HostName／DNSName／Online／TailscaleIPs 一个不落。
    #[test]
    fn peer_snapshot_reuses_node_summary_fields() {
        let node = peer(
            "mac-studio",
            "mac-studio.tail.ts.net.",
            true,
            &["100.64.0.5"],
        );
        assert_eq!(node.host, "mac-studio");
        assert_eq!(node.dns_name, "mac-studio.tail.ts.net.");
        assert!(node.online);
        assert_eq!(node.ips, vec!["100.64.0.5".to_string()]);
    }

    /// 名称对不上就回退 DNSName（去结尾点）；再不行用 Tailscale IP；全空兜底 key，不留空、不写「—」。
    #[test]
    fn display_name_falls_back_to_dns_then_ip() {
        assert_eq!(
            peer(
                "mac-studio",
                "mac-studio.tail.ts.net.",
                true,
                &["100.64.0.5"]
            )
            .display_name(),
            "mac-studio"
        );
        assert_eq!(
            peer("", "mac-studio.tail.ts.net.", true, &["100.64.0.5"]).display_name(),
            "mac-studio.tail.ts.net"
        );
        assert_eq!(
            peer("-", "", true, &["100.64.0.5"]).display_name(),
            "100.64.0.5"
        );
        let nameless = PeerNode::from_summary("nodekey".into(), node_summary(&json!({})));
        assert_eq!(nameless.display_name(), "nodekey", "全空兜底 key，不留空");
    }

    /// 链上 host 与 Peer 的比对：主机名、MagicDNS 全名／首段、Tailscale IP 任一命中。
    #[test]
    fn matches_accepts_host_dns_leaf_and_ip() {
        let node = peer(
            "mac-studio",
            "mac-studio.tail1234.ts.net.",
            true,
            &["100.64.0.5"],
        );
        for host in [
            "mac-studio",
            "MAC-STUDIO",
            "mac-studio.tail1234.ts.net",
            "mac-studio.tail1234.ts.net.",
            "100.64.0.5",
        ] {
            assert!(node.matches(host), "{host} 应命中");
        }
        for host in ["mac-mini", "100.64.0.6", ""] {
            assert!(!node.matches(host), "{host} 不该命中");
        }
    }

    /// 探测地址优先 Tailscale IP，缺 IP 才用 DNSName（去结尾点）与 HostName。
    #[test]
    fn probe_host_prefers_tailscale_ip() {
        assert_eq!(
            peer(
                "mac-studio",
                "mac-studio.tail.ts.net.",
                true,
                &["100.64.0.5"]
            )
            .probe_host(),
            Some("100.64.0.5")
        );
        assert_eq!(
            peer("mac-studio", "mac-studio.tail.ts.net.", true, &[]).probe_host(),
            Some("mac-studio.tail.ts.net")
        );
        assert_eq!(
            peer("mac-studio", "", true, &[]).probe_host(),
            Some("mac-studio")
        );
    }
}
