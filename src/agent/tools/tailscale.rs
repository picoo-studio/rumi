use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, BufReader, ErrorKind, Read},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use super::Tool;

pub struct Tailscale;

impl Tool for Tailscale {
    fn name(&self) -> &'static str {
        "rumi_tailscale"
    }

    fn description(&self) -> &'static str {
        "Operate devices in the current tailnet. action=status lists devices; action=ssh resolves a unique peer dynamically and runs a command via tailscale ssh. Never guess an SSH user: require explicit user@host or ~/.rumi/tailscale.json."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "ssh"],
                    "description": "status: list devices in tailnet; ssh: run command on target"
                },
                "include_offline": {
                    "type": "boolean",
                    "description": "Only for action=status. true returns offline peers as well."
                },
                "target": {
                    "type": "string",
                    "description": "Only for action=ssh. Include user@host, user@MagicDNS, or user@IP only when the user explicitly supplied the SSH username; never infer it from local login or tailnet ownership. Otherwise pass host-only and let ~/.rumi/tailscale.json resolve the user or fail. Names match case-insensitive prefixes, ignoring .local; ambiguous or missing peers fail with candidates."
                },
                "command": {
                    "type": "string",
                    "description": "Only for action=ssh. Shell command executed on target with `sh -lc`."
                }
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status");
        match action {
            "status" => {
                let include_offline = args
                    .get("include_offline")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw = run_status()?;
                summarize_status(&raw, include_offline)
            }
            "ssh" => {
                let target = required_str(args, "target")?;
                let command = required_str(args, "command")?;
                run_ssh(target, command)
            }
            other => Err(format!(
                "rumi_tailscale 不支持 action={other}，可选: status | ssh"
            )),
        }
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("rumi_tailscale 缺少字符串参数 {key}"))
}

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

fn summarize_status(status: &Value, include_offline: bool) -> Result<Value, String> {
    let self_node = status
        .get("Self")
        .ok_or("tailscale status 缺少 Self 字段")?;
    let peers_obj = status
        .get("Peer")
        .and_then(Value::as_object)
        .ok_or("tailscale status 缺少 Peer 字段")?;

    let mut peers: Vec<Value> = peers_obj.values().map(node_summary).collect();
    peers.sort_by_key(|node| {
        node.get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
    });
    if !include_offline {
        peers.retain(|node| node.get("online").and_then(Value::as_bool) == Some(true));
    }

    let total = peers_obj.len();
    let online_total = peers_obj
        .values()
        .filter(|node| node.get("Online").and_then(Value::as_bool) == Some(true))
        .count();
    Ok(json!({
        "self": node_summary(self_node),
        "peers": peers,
        "online_peers": online_total,
        "total_peers": total
    }))
}

fn run_ssh(target: &str, command: &str) -> Result<Value, String> {
    let destination = resolve_destination(target)?;
    let output = execute_ssh(&mut ssh_command(&destination, command))
        .map_err(|e| format!("[ssh_failed] 执行 tailscale ssh 失败: {e}"))?;
    ssh_result(&destination, output)
}

pub(crate) fn resolve_destination(target: &str) -> Result<String, String> {
    let (explicit_user, host) = parse_target(target)?;
    let status = run_status()?;
    let peer = resolve_peer(&status, host)?;
    let config_path = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".rumi/tailscale.json"));
    let user = resolve_user(explicit_user, peer, config_path.as_deref())?;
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

fn load_ssh_config(path: &Path) -> Result<SshConfig, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SshConfig::default()),
        Err(e) => return Err(format!("[config_error] 无法读取 {}: {e}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("[config_error] {} 格式错误: {e}", path.display()))
}

fn resolve_user(
    explicit: Option<&str>,
    peer: &Value,
    config_path: Option<&Path>,
) -> Result<String, String> {
    if let Some(user) = explicit {
        return Ok(user.to_string());
    }
    if let Some(path) = config_path {
        let config = load_ssh_config(path)?;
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
    Err("[ssh_user_required] 未指定 SSH 用户；请使用 user@host、user@MagicDNS 或 user@IP，或在 ~/.rumi/tailscale.json 的 ssh_users 中配置该 Peer；不会尝试本机用户名".into())
}

fn ssh_command(target: &str, command: &str) -> Command {
    let mut process = Command::new("tailscale");
    // OpenSSH joins remote arguments with spaces; preserve the sh -lc argument.
    let quoted = format!("'{}'", command.replace('\'', "'\\''"));
    process.args(["ssh", target, "sh", "-lc", &quoted]);
    process
}

fn execute_ssh(process: &mut Command) -> io::Result<Output> {
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr"));
    std::thread::scope(|scope| {
        let stdout_reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let mut bytes = Vec::new();
        let stderr_result = (|| -> io::Result<()> {
            loop {
                let mut line = Vec::new();
                if stderr.read_until(b'\n', &mut line)? == 0 {
                    return Ok(());
                }
                let has_url = line
                    .windows(b"https://".len())
                    .any(|part| part.eq_ignore_ascii_case(b"https://"));
                bytes.extend(line);
                // Check banners arrive before SSH exits; do not hide the link while it waits.
                if has_url
                    && ssh_error_category(&String::from_utf8_lossy(&bytes)).0
                        == "tailscale_check_required"
                {
                    return Ok(());
                }
            }
        })();
        let stop_result = if stderr_result.is_err()
            || ssh_error_category(&String::from_utf8_lossy(&bytes)).0 == "tailscale_check_required"
        {
            match child.kill() {
                Err(e) if e.kind() != ErrorKind::InvalidInput => Err(e),
                _ => Ok(()),
            }
        } else {
            Ok(())
        };
        let status = child.wait();
        let stdout = stdout_reader
            .join()
            .map_err(|_| io::Error::other("SSH stdout reader panicked"))?;
        stderr_result?;
        stop_result?;
        stderr.read_to_end(&mut bytes)?;
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: bytes,
        })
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
        let stdout = clip_utf8(&output.stdout, 4000);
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
        "stdout": clip_utf8(&output.stdout, 12000),
        "stderr": clip_utf8(&output.stderr, 4000),
        "exit_code": output.status.code()
    }))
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

fn clip_utf8(bytes: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(bytes).trim().to_string();
    if text.chars().count() <= max_chars {
        return text;
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}...(truncated)")
}
