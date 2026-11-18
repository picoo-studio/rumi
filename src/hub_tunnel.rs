use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tunnel {
    destination: String,
    local_port: u16,
    remote_port: u16,
}

fn paths(data: &Path) -> (PathBuf, PathBuf) {
    let dir = data.join("hub-tunnel");
    (dir.join("control"), dir.join("state.json"))
}

fn control(socket: &Path, destination: &str, action: &str) -> Result<(), String> {
    let output = Command::new("ssh")
        .args(["-S"])
        .arg(socket)
        .args(["-O", action, destination])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("执行 SSH 控制命令失败：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "SSH 隧道 {action} 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn load(data: &Path) -> Result<Tunnel, String> {
    let (_, state) = paths(data);
    let bytes = std::fs::read(&state)
        .map_err(|error| format!("读取隧道状态 {} 失败：{error}", state.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("隧道状态无效：{error}"))
}

pub(crate) fn status(data: &Path) -> Result<Value, String> {
    let (socket, _) = paths(data);
    let tunnel = load(data)?;
    control(&socket, &tunnel.destination, "check")?;
    Ok(json!({
        "tunnel": "running",
        "destination": tunnel.destination,
        "host": "127.0.0.1",
        "port": tunnel.local_port,
        "remote_port": tunnel.remote_port,
        "hub_authenticated": null
    }))
}

#[cfg(unix)]
pub(crate) fn connect(
    data: &Path,
    target: &str,
    local_port: u16,
    remote_port: u16,
) -> Result<Value, String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if local_port == 0 || remote_port == 0 {
        return Err("隧道端口须为 1-65535".into());
    }
    let destination = crate::agent::tools::tailscale::resolve_destination(target)?;
    let dir = data.join("hub-tunnel");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| {
            format!(
                "创建隧道目录 {} 失败（已有隧道时请先检查状态）：{error}",
                dir.display()
            )
        })?;
    let (socket, state) = paths(data);
    let tunnel = Tunnel {
        destination,
        local_port,
        remote_port,
    };
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&state)
            .map_err(|error| format!("创建隧道状态失败：{error}"))?;
        serde_json::to_writer(&mut file, &tunnel)
            .map_err(|error| format!("写隧道状态失败：{error}"))?;
        file.flush()
            .map_err(|error| format!("写隧道状态失败：{error}"))?;
        let forward = format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}");
        let output = Command::new("ssh")
            .args(["-f", "-N", "-M", "-S"])
            .arg(&socket)
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "-L",
                &forward,
                &tunnel.destination,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("启动 SSH 隧道失败：{error}"))?;
        if !output.status.success() {
            return Err(format!(
                "启动 SSH 隧道失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        status(data)
    })();
    if result.is_err() {
        // Never remove a control socket whose process may still be running.
        if !socket.exists() {
            match std::fs::remove_file(&state) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "隧道创建失败，清理状态文件失败：{error}；原错误：{}",
                        result.unwrap_err()
                    ))
                }
            }
            std::fs::remove_dir(&dir)
                .map_err(|error| format!("隧道创建失败，清理目录失败：{error}"))?;
        }
    }
    result
}

#[cfg(not(unix))]
pub(crate) fn connect(_: &Path, _: &str, _: u16, _: u16) -> Result<Value, String> {
    Err("SSH 隧道目前仅支持 Unix".into())
}
