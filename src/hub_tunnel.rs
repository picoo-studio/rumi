use std::fs;
use std::io;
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

fn tunnel_dir(data: &Path) -> PathBuf {
    data.join("runtime/hub-tunnel")
}

fn tunnel_dirs(data: &Path) -> [PathBuf; 2] {
    [tunnel_dir(data), data.join("hub-tunnel")]
}

#[cfg(unix)]
fn lock_path(data: &Path) -> PathBuf {
    data.join("runtime/hub-tunnel.lock")
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("检查隧道路径 {} 失败：{error}", path.display())),
    }
}

fn control_dir(dirs: &[PathBuf]) -> Result<Option<&Path>, String> {
    let mut found = None;
    for dir in dirs {
        if metadata(dir)?.is_some_and(|meta| !meta.is_dir()) {
            return Err(format!("隧道路径 {} 不是普通目录", dir.display()));
        }
        if metadata(&dir.join("control"))?.is_some() && found.replace(dir.as_path()).is_some() {
            return Err("新旧隧道目录均有控制路径，未自动选择".into());
        }
    }
    Ok(found)
}

fn control(socket: &Path, destination: &str, action: &str) -> Result<(), String> {
    let output = Command::new("ssh")
        .args(["-S"])
        .arg(socket)
        .args(["-O", action, "--", destination])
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

fn load(dir: &Path) -> Result<Tunnel, String> {
    let state = dir.join("state.json");
    let bytes = std::fs::read(&state)
        .map_err(|error| format!("读取隧道状态 {} 失败：{error}", state.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("隧道状态无效：{error}"))
}

pub(crate) fn status(data: &Path) -> Result<Value, String> {
    #[cfg(unix)]
    let _lock = match fs::File::open(lock_path(data)) {
        Ok(lock) => match lock.try_lock_shared() {
            Ok(()) => Some(lock),
            Err(fs::TryLockError::WouldBlock) => return Ok(json!({"tunnel": "starting"})),
            Err(fs::TryLockError::Error(error)) => {
                return Err(format!("锁定隧道状态失败：{error}"));
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("打开隧道锁失败：{error}")),
    };
    let dirs = tunnel_dirs(data);
    if let Some(dir) = control_dir(&dirs)? {
        return running_status(dir, &load(dir)?);
    }
    for dir in &dirs {
        if metadata(dir)?.is_some() {
            return Ok(json!({"tunnel": "stale"}));
        }
    }
    Ok(json!({"tunnel": "stopped"}))
}

fn running_status(dir: &Path, tunnel: &Tunnel) -> Result<Value, String> {
    control(&dir.join("control"), &tunnel.destination, "check")?;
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
fn clear_stale_dir(dir: &Path) -> Result<(), String> {
    if metadata(dir)?.is_none() {
        return Ok(());
    }
    let read = fs::read_dir(dir).map_err(|error| format!("读取隧道目录失败：{error}"))?;
    for entry in read {
        let entry = entry.map_err(|error| format!("读取隧道目录项失败：{error}"))?;
        if entry.file_name() != "state.json"
            || !metadata(&entry.path())?.is_some_and(|meta| meta.is_file())
        {
            return Err(format!("隧道目录 {} 含其他文件，未清理", dir.display()));
        }
    }
    let state = dir.join("state.json");
    if metadata(&state)?.is_some() {
        fs::remove_file(state).map_err(|error| format!("清理残留隧道状态失败：{error}"))?;
    }
    fs::remove_dir(dir).map_err(|error| format!("清理残留隧道目录失败：{error}"))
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
    let destination = crate::integrations::tailscale::resolve_destination(target)?;
    let dirs = tunnel_dirs(data);
    let dir = &dirs[0];
    let runtime = data.join("runtime");
    fs::create_dir_all(&runtime).map_err(|error| format!("创建运行目录失败：{error}"))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path(data))
        .map_err(|error| format!("打开隧道锁失败：{error}"))?;
    lock.try_lock()
        .map_err(|error| format!("锁定隧道启动失败：{error}"))?;
    if let Some(active) = control_dir(&dirs)? {
        return Err(format!(
            "隧道控制路径 {} 已存在；请先运行 tunnel-status",
            active.display()
        ));
    }
    clear_stale_dir(dir)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|error| {
            format!(
                "创建隧道目录 {} 失败（已有隧道时请先检查状态）：{error}",
                dir.display()
            )
        })?;
    let socket = dir.join("control");
    let state = dir.join("state.json");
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
                "--",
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
        running_status(dir, &tunnel)
    })();
    if let Err(error) = &result {
        // Never remove a control socket whose process may still be running.
        if metadata(&socket)?.is_none() {
            clear_stale_dir(dir).map_err(|cleanup| format!("{error}；{cleanup}"))?;
        }
    }
    result
}

#[cfg(not(unix))]
pub(crate) fn connect(_: &Path, _: &str, _: u16, _: u16) -> Result<Value, String> {
    Err("SSH 隧道目前仅支持 Unix".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn temp_data() -> PathBuf {
        let data = std::env::temp_dir().join(format!("rumi-tunnel-{}", rumi_core::protocol::nid()));
        fs::create_dir(&data).unwrap();
        data
    }

    #[test]
    fn status_distinguishes_absent_and_stale_state() {
        let data = temp_data();
        assert_eq!(status(&data).unwrap(), json!({"tunnel": "stopped"}));
        let legacy = data.join("hub-tunnel");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("state.json"), "{}").unwrap();
        assert_eq!(status(&data).unwrap(), json!({"tunnel": "stale"}));
        assert!(legacy.join("state.json").exists());
        fs::remove_file(legacy.join("state.json")).unwrap();
        fs::remove_dir(legacy).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn status_does_not_report_stale_while_connect_holds_the_lock() {
        let data = temp_data();
        let dir = tunnel_dir(&data);
        fs::create_dir_all(&dir).unwrap();
        let lock = fs::File::create(lock_path(&data)).unwrap();
        lock.try_lock().unwrap();
        assert_eq!(status(&data).unwrap(), json!({"tunnel": "starting"}));
        lock.unlock().unwrap(); // A concurrent fork may briefly keep the descriptor open.
        assert_eq!(status(&data).unwrap(), json!({"tunnel": "stale"}));
        fs::remove_dir(dir).unwrap();
        fs::remove_file(lock_path(&data)).unwrap();
        fs::remove_dir(data.join("runtime")).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn legacy_control_blocks_start_and_is_never_cleaned_as_stale() {
        let data = temp_data();
        let dirs = tunnel_dirs(&data);
        fs::create_dir_all(&dirs[0]).unwrap();
        fs::write(dirs[0].join("state.json"), "{}").unwrap();
        fs::create_dir(&dirs[1]).unwrap();
        let socket = dirs[1].join("control");
        let listener = UnixListener::bind(&socket).unwrap();
        assert_eq!(control_dir(&dirs).unwrap(), Some(dirs[1].as_path()));
        assert!(clear_stale_dir(&dirs[1]).is_err());
        assert!(socket.exists());
        clear_stale_dir(&dirs[0]).unwrap();
        assert!(!dirs[0].exists());
        drop(listener);
        fs::remove_file(socket).unwrap();
        fs::remove_dir(&dirs[1]).unwrap();
        fs::remove_dir(data.join("runtime")).unwrap();
        fs::remove_dir(data).unwrap();
    }
}
