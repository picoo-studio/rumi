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

#[cfg(test)]
mod tests {
    use super::*;

    fn status_fixture() -> Value {
        serde_json::from_str(include_str!("fixtures/tailscale-status.json")).unwrap()
    }

    struct ConfigFile(PathBuf);

    impl ConfigFile {
        fn new(contents: &str) -> Self {
            static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tailscale-tests");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{}-{id}.json", std::process::id()));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }
    }

    impl Drop for ConfigFile {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).unwrap();
        }
    }

    #[test]
    fn status_summary_filters_offline_nodes_by_default() {
        let status = status_fixture();
        let online = summarize_status(&status, false).unwrap();
        assert_eq!(online["total_peers"], 2);
        assert_eq!(online["online_peers"], 1);
        assert_eq!(online["peers"].as_array().unwrap().len(), 1);
        let all = summarize_status(&status, true).unwrap();
        assert_eq!(all["peers"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn ssh_requires_target_and_command() {
        assert!(Tailscale
            .call(&json!({"action":"ssh","target":"host-a"}))
            .is_err());
        assert!(Tailscale
            .call(&json!({"action":"ssh","command":"uname -a"}))
            .is_err());
    }

    #[test]
    fn resolves_names_dns_prefixes_local_suffix_and_ips_without_case_sensitivity() {
        let status = status_fixture();
        for target in [
            "host-a",
            "HOST-A.LOCAL",
            "HOST-A.TAIL",
            "HOST-A.TAIL.TEST.",
            "192.0.2.2",
            "2001:0DB8:0:0:0:0:0:2",
        ] {
            let peer = resolve_peer(&status, target).unwrap();
            assert_eq!(peer["HostName"], "host-a", "{target}");
            assert_eq!(peer_address(peer).unwrap(), "192.0.2.2");
        }
        for target in ["HOST-B", "host-b.local", "host-b.tail.test"] {
            let peer = resolve_peer(&status, target).unwrap();
            assert_eq!(peer["Online"], false);
        }
    }

    #[test]
    fn missing_and_ambiguous_targets_list_candidates_without_selecting_one() {
        let status = status_fixture();
        let missing = resolve_peer(&status, "host-missing").unwrap_err();
        assert!(missing.starts_with("[target_resolution_failed]"));
        assert!(missing.contains("host-a") && missing.contains("host-b"));
        let ambiguous = resolve_peer(&status, "HOST-").unwrap_err();
        assert!(ambiguous.starts_with("[target_ambiguous]"));
        assert!(ambiguous.contains("host-a") && ambiguous.contains("host-b"));
        for host in ["host-self", "192.0.2", ".local", ""] {
            assert!(resolve_peer(&status, host).is_err(), "{host}");
        }
        let empty = resolve_peer(&json!({"Peer": {}}), "host-a").unwrap_err();
        assert!(empty.contains("候选: []"));
        assert!(resolve_peer(&json!({}), "host-a")
            .unwrap_err()
            .starts_with("[target_resolution_failed]"));
    }

    #[test]
    fn exact_match_does_not_override_another_prefix_match() {
        let mut status = status_fixture();
        status["Peer"]["peer-b"]["HostName"] = json!("host-a-extra");
        assert!(resolve_peer(&status, "host-a")
            .unwrap_err()
            .starts_with("[target_ambiguous]"));
        assert_eq!(
            resolve_peer(&status, "host-a.tail.test").unwrap()["HostName"],
            "host-a"
        );
    }

    #[test]
    fn duplicate_aliases_on_one_peer_do_not_make_it_ambiguous() {
        let mut status = status_fixture();
        status["Peer"]["peer-a"]["DNSName"] = json!("host-a.");
        assert_eq!(
            resolve_peer(&status, "host-a").unwrap()["HostName"],
            "host-a"
        );
    }

    #[test]
    fn hostnames_with_spaces_are_resolved_before_building_ssh_destination() {
        let mut status = status_fixture();
        status["Peer"]["peer-a"]["HostName"] = json!("host a");
        let (user, host) = parse_target("user-x@HOST A.local").unwrap();
        assert_eq!(user, Some("user-x"));
        let peer = resolve_peer(&status, host).unwrap();
        assert_eq!(peer_address(peer).unwrap(), "192.0.2.2");
    }

    #[test]
    fn destination_uses_dns_only_when_no_ip_and_never_uses_os_hostname() {
        let mut peer = json!({
            "HostName": "host-a",
            "DNSName": "host-a.tail.test.",
            "TailscaleIPs": ["invalid-ip"]
        });
        assert_eq!(peer_address(&peer).unwrap(), "host-a.tail.test");
        peer["DNSName"] = json!("");
        assert!(peer_address(&peer)
            .unwrap_err()
            .starts_with("[target_resolution_failed]"));
    }

    #[test]
    fn explicit_user_overrides_config_even_when_config_is_invalid() {
        let status = status_fixture();
        let peer = resolve_peer(&status, "host-a").unwrap();
        let broken = ConfigFile::new("not json");
        assert_eq!(
            resolve_user(Some("user-x"), peer, Some(&broken.0)).unwrap(),
            "user-x"
        );
        assert!(resolve_user(None, peer, Some(&broken.0))
            .unwrap_err()
            .starts_with("[config_error]"));
    }

    #[test]
    fn config_matches_full_peer_aliases_and_ips_but_not_prefixes() {
        let status = status_fixture();
        for host in [
            "HOST-A.LOCAL.",
            "HOST-A.TAIL.TEST.",
            "192.0.2.2",
            "2001:0DB8::2",
        ] {
            let config = ConfigFile::new(&json!({"ssh_users": {host: "user-x"}}).to_string());
            let peer = resolve_peer(&status, "host-a").unwrap();
            assert_eq!(
                resolve_user(None, peer, Some(&config.0)).unwrap(),
                "user-x",
                "{host}"
            );
        }
        let prefix = ConfigFile::new(r#"{"ssh_users":{"host-":"user-x"}}"#);
        let peer = resolve_peer(&status, "host-a").unwrap();
        assert!(resolve_user(None, peer, Some(&prefix.0))
            .unwrap_err()
            .starts_with("[ssh_user_required]"));
    }

    #[test]
    fn missing_user_never_uses_status_owner_or_local_username() {
        let status = status_fixture();
        let peer = resolve_peer(&status, "host-a").unwrap();
        let empty = ConfigFile::new("{}");
        for path in [None, Some(empty.0.as_path())] {
            let error = resolve_user(None, peer, path).unwrap_err();
            assert!(error.starts_with("[ssh_user_required]"));
            assert!(error.contains("user@host"));
        }
        let missing = empty.0.with_extension("missing");
        assert!(resolve_user(None, peer, Some(&missing))
            .unwrap_err()
            .starts_with("[ssh_user_required]"));
    }

    #[test]
    fn conflicting_or_invalid_config_fails_instead_of_guessing() {
        let status = status_fixture();
        let peer = resolve_peer(&status, "host-a").unwrap();
        for contents in [
            r#"{"ssh_users":{"host-a":"user-x","host-a.tail.test":"user-y"}}"#,
            r#"{"ssh_users":{"host-a":""}}"#,
            r#"{"ssh_users":{"host-a":"user x"}}"#,
            r#"{"ssh_users":{"host-a":"-user-x"}}"#,
            r#"{"ssh_users":{"host-a":"user-x@host-b"}}"#,
            r#"{"unknown":"user-x"}"#,
            r#"{"ssh_users":{"host-a":false}}"#,
        ] {
            let config = ConfigFile::new(contents);
            assert!(
                resolve_user(None, peer, Some(&config.0))
                    .unwrap_err()
                    .starts_with("[config_error]"),
                "{contents}"
            );
        }
        let same =
            ConfigFile::new(r#"{"ssh_users":{"host-a":"user-x","host-a.tail.test":"user-x"}}"#);
        assert_eq!(resolve_user(None, peer, Some(&same.0)).unwrap(), "user-x");
        assert!(load_ssh_config(same.0.parent().unwrap())
            .unwrap_err()
            .starts_with("[config_error]"));
    }

    #[test]
    fn parses_explicit_user_and_rejects_malformed_targets() {
        assert_eq!(
            parse_target("user-x@host-a").unwrap(),
            (Some("user-x"), "host-a")
        );
        assert_eq!(parse_target("host-a").unwrap(), (None, "host-a"));
        assert_eq!(
            parse_target("user-x@2001:db8::2").unwrap(),
            (Some("user-x"), "2001:db8::2")
        );
        for target in [
            "",
            "@host-a",
            "user-x@",
            "user-x@host-a@host-b",
            "-host-a",
            "-user-x@host-a",
            "user x@host-a",
            "user-x@host\ta",
            "host-a\n",
        ] {
            assert!(parse_target(target).is_err(), "{target:?}");
        }
    }

    #[cfg(unix)]
    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        use std::os::unix::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    #[cfg(unix)]
    fn classifies_policy_check_network_and_unknown_errors_and_preserves_links() {
        for (stderr, expected) in [
            ("tailscale: access denied", "ssh_user_denied"),
            ("Permission denied (tailscale).", "ssh_user_denied"),
            (
                "tailscale: tailnet policy does not permit you to SSH as user \"user-x\"",
                "ssh_user_denied",
            ),
            ("user user-x not allowed", "ssh_user_denied"),
            ("dial tcp: i/o timeout", "network_unreachable"),
            ("connect: no route to host", "network_unreachable"),
            ("Connection refused", "network_unreachable"),
            ("peer offline", "network_unreachable"),
            (
                "To authenticate, visit: https://control.example.test/check/fake-token",
                "tailscale_check_required",
            ),
            ("unrecognized failure", "ssh_failed"),
        ] {
            let error = ssh_result("user-x@host-a", output(255, "", stderr)).unwrap_err();
            assert!(error.starts_with(&format!("[{expected}]")), "{error}");
            assert!(error.contains(stderr));
            assert!(error.contains("exit=255"));
        }
        let link = "https://login.tailscale.com/a/fake-check-token?next=%2F&case=AbC";
        let stderr = format!(
            "{}\nTo authenticate, visit:\n{link}\n",
            "banner\n".repeat(900)
        );
        let error = ssh_result("user-x@host-a", output(1, "", &stderr)).unwrap_err();
        assert!(error.starts_with("[tailscale_check_required]"));
        assert!(error.contains(&stderr));
        assert!(error.contains(link));
        assert!(error.contains("浏览器"));
    }

    #[test]
    #[cfg(unix)]
    fn preserves_success_shape_and_remote_command_failure() {
        let result = ssh_result("user-x@host-a", output(0, "test-output\n", "")).unwrap();
        assert_eq!(
            result,
            json!({
                "target": "user-x@host-a",
                "stdout": "test-output",
                "stderr": "",
                "exit_code": 0
            })
        );
        let error = ssh_result(
            "user-x@host-a",
            output(7, "partial output", "command failed"),
        )
        .unwrap_err();
        assert!(error.starts_with("[ssh_failed]"));
        assert!(error.contains("exit=7") && error.contains("partial output"));
        let error = ssh_result(
            "user-x@host-a",
            output(1, "", "Permission denied opening file"),
        )
        .unwrap_err();
        assert!(error.starts_with("[ssh_failed]"));
    }

    #[test]
    #[cfg(unix)]
    fn builds_resolved_destination_and_preserves_remote_shell_quoting() {
        let status = status_fixture();
        let (user, host) = parse_target("user-x@HOST-A.LOCAL").unwrap();
        let peer = resolve_peer(&status, host).unwrap();
        let user = resolve_user(user, peer, None).unwrap();
        let destination = format!("{user}@{}", peer_address(peer).unwrap());
        let script = "printf '%s\\n' 'a b' \"c'd\"; printf '%s' done";
        let command = ssh_command(&destination, script);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(&args[..4], ["ssh", "user-x@192.0.2.2", "sh", "-lc"]);
        let remote_command = args[2..].join(" ");
        let result = Command::new("sh")
            .args(["-c", &remote_command])
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).unwrap(), "a b\nc'd\ndone");
    }

    #[test]
    #[cfg(unix)]
    fn check_banner_returns_before_process_exits_and_keeps_complete_url() {
        let link = "https://login.tailscale.com/a/fake-token?next=%2F&case=AbC";
        let script = format!("printf '%s\\n' 'To authenticate, visit:' '{link}' >&2; exec sleep 5");
        let start = std::time::Instant::now();
        let result = execute_ssh(Command::new("sh").args(["-c", &script])).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        let error = ssh_result("user-x@host-a", result).unwrap_err();
        assert!(error.starts_with("[tailscale_check_required]"));
        assert!(error.contains(link));
    }

    #[test]
    #[cfg(unix)]
    fn execution_drains_stdout_and_stderr_without_deadlock() {
        let script = "i=0; while [ \"$i\" -lt 10000 ]; do printf '%s\\n' fake-output; printf '%s\\n' fake-error >&2; i=$((i + 1)); done";
        let result = execute_ssh(Command::new("sh").args(["-c", script])).unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), "fake-output\n".len() * 10000);
        assert_eq!(result.stderr.len(), "fake-error\n".len() * 10000);
    }

    #[test]
    #[cfg(unix)]
    fn fake_cli_child() {
        let Ok(target) = std::env::var("RUMI_TAILSCALE_TEST_TARGET") else {
            return;
        };
        let expected = std::env::var("RUMI_TAILSCALE_TEST_EXPECTED").unwrap();
        let result = Tailscale.call(&json!({
            "action": "ssh", "target": target, "command": "uname -s"
        }));
        if expected.starts_with('[') {
            assert!(result.unwrap_err().starts_with(&expected));
        } else {
            let result = result.unwrap();
            assert_eq!(result["target"], expected);
            assert_eq!(result["stdout"], "fake-output");
        }
    }

    #[test]
    #[cfg(unix)]
    fn fake_cli_verifies_status_lookup_user_priority_and_no_ssh_on_resolution_errors() {
        use std::os::unix::fs::PermissionsExt;

        let marker = ConfigFile::new("{}");
        let root = marker.0.with_extension("dir");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join(".rumi")).unwrap();
        let executable = root.join("tailscale");
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$FAKE_LOG\"\ncase \"$1\" in\nstatus) cat \"$FAKE_STATUS\" ;;\nssh) printf '%s\\n' fake-output ;;\n*) exit 99 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(root.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let log = root.join("calls.log");
        let config_path = root.join(".rumi/tailscale.json");
        for (target, config, expected) in [
            ("user-x@HOST-A.LOCAL", Some("not json"), "user-x@192.0.2.2"),
            ("host-a", None, "[ssh_user_required]"),
            ("user-x@host-", None, "[target_ambiguous]"),
            ("user-x@host-missing", None, "[target_resolution_failed]"),
            (
                "host-a",
                Some(r#"{"ssh_users":{"host-a.tail.test":"user-y"}}"#),
                "user-y@192.0.2.2",
            ),
        ] {
            if config_path.exists() {
                std::fs::remove_file(&config_path).unwrap();
            }
            if let Some(config) = config {
                std::fs::write(&config_path, config).unwrap();
            }
            std::fs::write(&log, "").unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agent::tools::tailscale::tests::fake_cli_child",
                    "--nocapture",
                ])
                .env("HOME", &root)
                .env("PATH", &path)
                .env("FAKE_LOG", &log)
                .env(
                    "FAKE_STATUS",
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("src/agent/tools/fixtures/tailscale-status.json"),
                )
                .env("RUMI_TAILSCALE_TEST_TARGET", target)
                .env("RUMI_TAILSCALE_TEST_EXPECTED", expected)
                .output()
                .unwrap();
            assert!(child.status.success(), "{target}: {child:?}");
            let calls = std::fs::read_to_string(&log).unwrap();
            let expected_calls = if expected.starts_with('[') {
                "status\n--json\n".to_string()
            } else {
                format!("status\n--json\nssh\n{expected}\nsh\n-lc\n'uname -s'\n")
            };
            assert_eq!(calls, expected_calls, "{target}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
