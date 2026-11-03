use serde_json::{json, Value};
use std::process::Command;

use super::Tool;

pub struct Tailscale;

impl Tool for Tailscale {
    fn name(&self) -> &'static str {
        "rumi_tailscale"
    }

    fn description(&self) -> &'static str {
        "Operate devices in the current tailnet. action=status lists devices; action=ssh runs a command on a target via tailscale ssh."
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
                    "description": "Only for action=ssh. Target device name, tailnet DNS, or IP."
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
        .map_err(|e| format!("执行 tailscale status 失败: {e}"))?;
    if !output.status.success() {
        let stderr = clip_utf8(&output.stderr, 4000);
        let code = output
            .status
            .code()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "signal".to_string());
        return Err(format!("tailscale status 失败 (exit={code}): {stderr}"));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("tailscale status JSON 解析失败: {e}"))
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
    let output = Command::new("tailscale")
        .args(["ssh", target, "--", "sh", "-lc", command])
        .output()
        .map_err(|e| format!("执行 tailscale ssh 失败: {e}"))?;
    if !output.status.success() {
        let stderr = clip_utf8(&output.stderr, 4000);
        let stdout = clip_utf8(&output.stdout, 4000);
        let code = output
            .status
            .code()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "signal".to_string());
        return Err(format!(
            "tailscale ssh 到 {target} 执行失败 (exit={code}); stderr: {stderr}; stdout: {stdout}"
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

    #[test]
    fn status_summary_filters_offline_nodes_by_default() {
        let status = json!({
            "Self": {"HostName":"mac-studio","Online":true,"DNSName":"mac.tail.ts.net","OS":"macOS","User":"u","TailscaleIPs":["100.1.1.1"]},
            "Peer": {
                "a": {"HostName":"smc","Online":true,"DNSName":"smc.tail.ts.net","OS":"linux","User":"u","TailscaleIPs":["100.1.1.2"]},
                "b": {"HostName":"ipad","Online":false,"DNSName":"ipad.tail.ts.net","OS":"ios","User":"u","TailscaleIPs":["100.1.1.3"]}
            }
        });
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
            .call(&json!({"action":"ssh","target":"smc"}))
            .is_err());
        assert!(Tailscale
            .call(&json!({"action":"ssh","command":"uname -a"}))
            .is_err());
    }
}
