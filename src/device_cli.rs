use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub(crate) fn entry(args: &[String]) -> i32 {
    let mut action = "sync";
    let mut subaction = "";
    let mut data: Option<String> = None;
    let mut device = String::new();
    let mut role = String::new();
    let mut roles = String::new();
    let mut local_port = None;
    let mut remote_port = None;
    let mut i = 0usize;
    if let Some(first) = args.first() {
        if !first.starts_with('-') {
            action = first;
            i = 1;
            if action == "role" && i < args.len() && !args[i].starts_with('-') {
                subaction = &args[i];
                i += 1;
            }
        }
    }
    while i < args.len() {
        match args[i].as_str() {
            "--data" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --data 参数");
                    return 1;
                }
                data = Some(args[i].clone());
            }
            "--device" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --device 参数");
                    return 1;
                }
                device = args[i].clone();
            }
            "--role" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --role 参数");
                    return 1;
                }
                role = args[i].clone();
            }
            "--roles" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("缺少 --roles 参数");
                    return 1;
                }
                roles = args[i].clone();
            }
            "--local-port" | "--remote-port" => {
                let flag = args[i].as_str();
                i += 1;
                let port = args.get(i).and_then(|value| value.parse::<u16>().ok());
                if port.is_none() || port == Some(0) {
                    eprintln!("{flag} 须为 1-65535");
                    return 1;
                }
                if flag == "--local-port" {
                    local_port = port;
                } else {
                    remote_port = port;
                }
            }
            other => {
                eprintln!("未知参数 {other}");
                return 1;
            }
        }
        i += 1;
    }
    if action != "tunnel-connect" && (local_port.is_some() || remote_port.is_some()) {
        eprintln!("端口参数仅用于 tunnel-connect");
        return 1;
    }
    match action {
        "sync" => {
            let dir = crate::cli::data_dir(data.as_deref());
            match sync_tailscale(&dir) {
                Ok(count) => {
                    println!(
                        "已同步 {count} 台设备到 {}",
                        crate::short_path(&crate::client::device::linked_devices_path(&dir))
                    );
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        "list" => {
            let dir = crate::cli::data_dir(data.as_deref());
            let linked = crate::client::device::load_linked_devices(&dir);
            if linked.devices.is_empty() {
                println!("没有设备配置");
                return 0;
            }
            for name in linked.devices {
                let roles = linked.roles.get(&name).cloned().unwrap_or_default();
                if roles.is_empty() {
                    println!("{name}");
                } else {
                    println!("{name}\troles={}", roles.join(","));
                }
            }
            0
        }
        "status" | "connection-status" => {
            if !role.is_empty()
                || !roles.is_empty()
                || local_port.is_some()
                || remote_port.is_some()
            {
                eprintln!("{action} 不接受 --role/--roles/端口参数");
                return 1;
            }
            let dir = crate::cli::data_dir(data.as_deref());
            let result = if action == "status" {
                crate::agent::tools::devices::device_status(&dir, &device)
            } else {
                crate::agent::tools::devices::connection_status(&dir, &device)
            };
            match result {
                Ok(result) => {
                    println!("{result}");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        "tunnel-connect" | "tunnel-status" => {
            let dir = crate::cli::data_dir(data.as_deref());
            let result = if action == "tunnel-status" {
                if !device.is_empty()
                    || local_port.is_some()
                    || remote_port.is_some()
                    || !role.is_empty()
                    || !roles.is_empty()
                {
                    Err("tunnel-status 不接受这些参数".into())
                } else {
                    crate::hub_tunnel::status(&dir)
                }
            } else if device.is_empty()
                || local_port.is_none()
                || remote_port.is_none()
                || !role.is_empty()
                || !roles.is_empty()
            {
                Err("tunnel-connect 需要 --device、--local-port 和 --remote-port".into())
            } else {
                crate::hub_tunnel::connect(&dir, &device, local_port.unwrap(), remote_port.unwrap())
            };
            match result {
                Ok(value) => {
                    println!("{value}");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        "role" => {
            let dir = crate::cli::data_dir(data.as_deref());
            match subaction {
                "set" => {
                    if device.trim().is_empty() {
                        eprintln!("role set 需要 --device");
                        return 1;
                    }
                    let roles: Vec<String> = roles
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect();
                    match crate::client::device::set_device_roles(&dir, &device, roles) {
                        Ok(()) => {
                            let current = crate::client::device::device_roles(&dir, &device);
                            if current.is_empty() {
                                println!("已清空 {} 的 roles", device.trim());
                            } else {
                                println!(
                                    "已设置 {} 的 roles: {}",
                                    device.trim(),
                                    current.join(",")
                                );
                            }
                            0
                        }
                        Err(error) => {
                            eprintln!("{error}");
                            1
                        }
                    }
                }
                "add" | "remove" => {
                    if device.trim().is_empty() || role.trim().is_empty() {
                        eprintln!("role {subaction} 需要 --device 和 --role");
                        return 1;
                    }
                    let mut current = crate::client::device::device_roles(&dir, &device);
                    if subaction == "add" {
                        current.push(role.clone());
                    } else {
                        current.retain(|item| !item.eq_ignore_ascii_case(role.trim()));
                    }
                    match crate::client::device::set_device_roles(&dir, &device, current) {
                        Ok(()) => {
                            let updated = crate::client::device::device_roles(&dir, &device);
                            println!(
                                "{} {} role 成功：{}",
                                device.trim(),
                                if subaction == "add" {
                                    "添加"
                                } else {
                                    "移除"
                                },
                                if updated.is_empty() {
                                    "(空)".into()
                                } else {
                                    updated.join(",")
                                }
                            );
                            0
                        }
                        Err(error) => {
                            eprintln!("{error}");
                            1
                        }
                    }
                }
                _ => {
                    eprintln!(
                        "用法: rumi device role set --device NAME --roles a,b [--data DIR]\n      rumi device role add --device NAME --role ROLE [--data DIR]\n      rumi device role remove --device NAME --role ROLE [--data DIR]"
                    );
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "用法: rumi device sync [--data DIR]\n      rumi device list [--data DIR]\n      rumi device connection-status --device TARGET [--data DIR]\n      rumi device tunnel-connect --device TARGET --local-port PORT --remote-port PORT [--data DIR]\n      rumi device tunnel-status [--data DIR]\n      rumi device role <set|add|remove> ..."
            );
            1
        }
    }
}

fn sync_tailscale(data: &Path) -> Result<usize, String> {
    let status = run_status()?;
    let labels = labels_from_status(&status)?;
    crate::client::device::save_linked_devices(data, labels)
}

fn run_status() -> Result<Value, String> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .map_err(|e| format!("执行 tailscale status 失败: {e}"))?;
    if !output.status.success() {
        let stderr = clip_utf8(&output.stderr, 2000);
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

fn labels_from_status(status: &Value) -> Result<Vec<String>, String> {
    let mut labels = BTreeSet::new();
    let self_node = status
        .get("Self")
        .ok_or("tailscale status 缺少 Self 字段")?;
    collect_label(&mut labels, self_node);
    let peers = status
        .get("Peer")
        .and_then(Value::as_object)
        .ok_or("tailscale status 缺少 Peer 字段")?;
    for peer in peers.values() {
        collect_label(&mut labels, peer);
    }
    Ok(labels.into_iter().collect())
}

fn collect_label(labels: &mut BTreeSet<String>, node: &Value) {
    if let Some(label) = node_label(node) {
        labels.insert(label);
    }
}

fn node_label(node: &Value) -> Option<String> {
    let host = node.get("HostName").and_then(Value::as_str).unwrap_or("");
    let dns = node.get("DNSName").and_then(Value::as_str).unwrap_or("");
    let candidate = if !host.trim().is_empty() {
        host
    } else {
        dns.split('.').next().unwrap_or("")
    };
    let normalized = crate::client::device::normalize_device(candidate);
    (!normalized.is_empty()).then_some(normalized)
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
    use serde_json::json;

    #[test]
    fn labels_parse_from_self_and_peers() {
        let status = json!({
            "Self": {"HostName":"Mac Studio"},
            "Peer": {
                "a": {"HostName":"SMC20502"},
                "b": {"DNSName":"ipad.tail.ts.net"}
            }
        });
        let labels = labels_from_status(&status).unwrap();
        assert_eq!(
            labels,
            vec![
                "Mac Studio".to_string(),
                "SMC20502".to_string(),
                "ipad".to_string()
            ]
        );
    }
}
