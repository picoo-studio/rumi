use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

pub(crate) fn entry(args: &[String]) -> i32 {
    let mut action = "sync";
    let mut data: Option<String> = None;
    let mut i = 0usize;
    if let Some(first) = args.first() {
        if !first.starts_with('-') {
            action = first;
            i = 1;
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
            other => {
                eprintln!("未知参数 {other}");
                return 1;
            }
        }
        i += 1;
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
        _ => {
            eprintln!("用法: rumi device sync [--data DIR]");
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
