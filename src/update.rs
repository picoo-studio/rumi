//! Shared CLI/TUI update and deferred activation.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RUMI_BIN_NAME: &str = "rumi";

pub(crate) fn run() -> Result<String, String> {
    run_at(&crate::cli::data_dir(None))
}

pub(crate) fn run_at(data: &Path) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let (_, _, repo) = crate::client::device::run_origin_update(&cwd)?;
    let deployment = crate::device_state::collect_at(data, &repo);
    if !deployment.errors.is_empty() {
        return Err(format!(
            "更新状态采集不完整：{}",
            deployment.errors.join("；")
        ));
    }
    let head = deployment
        .repository
        .head
        .as_deref()
        .ok_or("缺少源码 HEAD")?;
    let sha = deployment
        .release
        .sha
        .as_deref()
        .ok_or("缺少 release sha")?;
    if !crate::client::device::runtime_matches_target(sha, head) {
        return Err("release 与源码 HEAD 不一致，未重启任何进程".into());
    }
    let binary = Path::new(&deployment.release.path);
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = resolve_install_target(
        &current,
        std::env::var_os("PATH").as_deref(),
        std::ffi::OsStr::new(RUMI_BIN_NAME),
        binary,
    )?;
    install_binary(binary, &target)?;
    let processes = crate::client::device::collect_runtime_processes(data)?;
    let runners = crate::cli::restart_outdated_runners(&processes, binary, &deployment)?;
    let hub = request_hub(binary, data, None)?;
    Ok(format!(
        "HEAD={head} 二进制={} runner={} hub={hub}",
        deployment
            .release
            .version
            .as_deref()
            .ok_or("缺少二进制版本")?,
        if runners.is_empty() {
            "无需"
        } else {
            "已重启"
        },
    ))
}

pub(crate) fn reload(
    data: &Path,
    host: &str,
    port: u16,
    token: &str,
    running_build: std::time::SystemTime,
) -> Result<(String, bool), String> {
    let binary = path_binary().ok_or("PATH 中找不到 rumi 二进制")?;
    let hub = request_hub(&binary, data, Some((host, port, token)))?;
    let reload_tui = newer_binary(&binary, running_build);
    Ok((
        format!(
            "hub={hub} TUI={}",
            if reload_tui {
                "延后（空闲后重载）"
            } else {
                "无需"
            }
        ),
        reload_tui,
    ))
}

pub(crate) fn path_binary() -> Option<PathBuf> {
    let entry = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(RUMI_BIN_NAME))
        .find(|path| is_executable_file(path))?;
    let resolved = std::fs::canonicalize(entry).ok()?;
    if is_native_binary(&resolved) {
        Some(resolved)
    } else {
        std::env::current_exe()
            .ok()
            .and_then(|path| std::fs::canonicalize(path).ok())
    }
}

pub(crate) fn newer_binary(binary: &Path, started: std::time::SystemTime) -> bool {
    std::fs::metadata(binary)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| modified > started)
}

fn protected_hub(data: &Path, port: u16) -> bool {
    port == 18787 || protected_data_dir(data)
}

pub(crate) fn protected_data_dir(data: &Path) -> bool {
    crate::client::device::load_preferred_hub(data)
        .ok()
        .is_some_and(|hub| hub.port == Some(18787))
        || data.components().any(|part| part.as_os_str() == "18787")
        || std::fs::canonicalize(data)
            .ok()
            .is_some_and(|path| path.components().any(|part| part.as_os_str() == "18787"))
}

#[derive(Debug, PartialEq, Eq)]
enum HubAction {
    Skip,
    Unchanged,
    Deferred,
}

fn hub_action(data: &Path, meta: &crate::cli::HubMeta, binary: &Path) -> Result<HubAction, String> {
    let Some(launch) = &meta.launch else {
        return Ok(HubAction::Skip);
    };
    if protected_hub(data, launch.port) {
        return Ok(HubAction::Skip);
    }
    let build = crate::cli::exe_build(binary).ok_or("读不到新二进制版本")?;
    let timestamp = |stamp: &str| {
        stamp
            .split_once('+')
            .and_then(|(time, _)| time.parse::<u128>().ok())
    };
    let old = timestamp(&meta.build).ok_or("hub 构建时间未知，未重启")?;
    let new = timestamp(&build).ok_or("新二进制构建时间未知，未重启")?;
    if new <= old {
        return Ok(HubAction::Unchanged);
    }
    Ok(HubAction::Deferred)
}

fn request_hub(
    binary: &Path,
    data: &Path,
    connection: Option<(&str, u16, &str)>,
) -> Result<String, String> {
    if connection
        .is_some_and(|(host, port, _)| !crate::cli::is_loopback(host) || protected_hub(data, port))
    {
        return Ok("无需（远端或 18787，已跳过）".into());
    }
    let Some(meta) = crate::cli::read_hub_meta(data) else {
        return Ok("无需（非本机 hub）".into());
    };
    match hub_action(data, &meta, binary)? {
        HubAction::Skip => return Ok("无需（受保护或缺少启动配置，已跳过）".into()),
        HubAction::Unchanged => return Ok("无需".into()),
        HubAction::Deferred => {}
    }
    let launch = meta.launch.as_ref().ok_or("缺少 hub 启动配置")?;
    if connection.is_some_and(|(_, port, _)| port != launch.port) {
        return Err("hub.json 端口与当前连接不符，未重启".into());
    }
    let processes = crate::client::device::collect_runtime_processes(data)?;
    let process = processes
        .iter()
        .find(|process| process.pid == meta.pid && process.role == "hub")
        .ok_or("hub.json PID 不属于本机 hub，未重启")?;
    let tokens = crate::cli::split_command_tokens(&process.command);
    let token = if let Some((_, _, token)) = connection {
        token.to_owned()
    } else {
        match launch
            .token_file
            .clone()
            .or_else(|| crate::cli::command_option(&tokens, "--token-file").map(PathBuf::from))
        {
            Some(path) => std::fs::read_to_string(path)
                .map_err(|e| format!("读取 hub token 文件失败：{e}"))?,
            None => crate::cli::command_option(&tokens, "--token").unwrap_or_default(),
        }
    };
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("reload.log"))
        .map_err(|e| e.to_string())?;
    let mut command = Command::new(binary);
    command
        .arg("__reload-hub")
        .arg(data)
        .arg(meta.pid.to_string())
        .arg(&meta.build)
        .arg(&process.started_at)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动延后重载失败：{e}"))?;
    let result = child
        .stdin
        .take()
        .ok_or("无法写入重载凭据")?
        .write_all(token.as_bytes());
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("传递重载凭据失败：{error}"));
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("reload.lock"))
        .map_err(|e| e.to_string())?;
    for _ in 0..40 {
        match lock.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok("延后（空闲后重启）".into());
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.to_string()),
            Ok(()) => lock.unlock().map_err(|e| e.to_string())?,
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                return Err(format!("延后重载进程失败：{status}，详见 reload.log"));
            }
            let current = crate::cli::read_hub_meta(data).ok_or("重载后缺少 hub.json")?;
            if current.pid != meta.pid {
                return Ok("已重启".into());
            }
            return Err("延后重载未接管，详见 reload.log".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child
        .kill()
        .map_err(|e| format!("停止未就绪重载进程失败：{e}"))?;
    child.wait().map_err(|e| e.to_string())?;
    Err("延后重载进程未在 2 秒内就绪，已停止".into())
}

pub(crate) async fn worker(args: &[String]) -> Result<(), String> {
    if args.len() != 4 {
        return Err("无效重载参数".into());
    }
    let data = Path::new(&args[0]);
    if protected_data_dir(data)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == 18787)
    {
        return Ok(());
    }
    let pid: u32 = args[1].parse().map_err(|_| "无效 hub PID")?;
    if crate::device_state::process_start(pid)? != args[3] {
        return Err("hub PID 已替换，取消重载".into());
    }
    let mut token = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut token).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("reload.lock"))
        .map_err(|e| e.to_string())?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(format!("锁定延后重载失败：{error}"));
        }
    }
    let binary = std::env::current_exe().map_err(|e| e.to_string())?;
    while let Some(launch) = wait_until_idle(data, pid, &args[2], &binary).await? {
        if crate::cli::reload_hub_force("127.0.0.1", launch.port, &token, data).await? {
            break;
        }
    }
    Ok(())
}

async fn wait_until_idle(
    data: &Path,
    pid: u32,
    expected_build: &str,
    binary: &Path,
) -> Result<Option<crate::cli::HubLaunch>, String> {
    let start = crate::device_state::process_start(pid)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(86400);
    loop {
        let meta = crate::cli::read_hub_meta(data).ok_or("重载等待期间 hub.json 消失")?;
        if meta.pid != pid || meta.build != expected_build {
            return Ok(None);
        }
        if crate::device_state::process_start(pid)? != start {
            return Err("hub PID 已替换，取消重载".into());
        }
        if hub_action(data, &meta, binary)? != HubAction::Deferred {
            return Ok(None);
        }
        if crate::cli::active_running_jobs(data) == 0 {
            return Ok(meta.launch);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("延后重载等待超过 24 小时，未重启".into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn resolve_install_target(
    current_exe: &std::path::Path,
    path: Option<&std::ffi::OsStr>,
    binary_name: &std::ffi::OsStr,
    build_binary: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let current =
        std::fs::canonicalize(current_exe).map_err(|e| format!("解析当前二进制失败: {e}"))?;
    let build = std::fs::canonicalize(build_binary)
        .map_err(|e| format!("找不到编译产物 {}: {e}", build_binary.display()))?;
    if let Some(paths) = path {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(binary_name);
            if !is_executable_file(&candidate) {
                continue;
            }
            let resolved = std::fs::canonicalize(&candidate)
                .map_err(|e| format!("解析 PATH 落点 {} 失败: {e}", candidate.display()))?;
            return if is_native_binary(&resolved) && resolved != current && resolved != build {
                Ok(resolved)
            } else if current == build {
                Ok(build)
            } else {
                Ok(current)
            };
        }
    }
    if current == build {
        return Ok(build);
    }
    Ok(current)
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_native_binary(path: &std::path::Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0; 4];
    if std::io::Read::read_exact(&mut file, &mut magic).is_err() {
        return false;
    }
    magic == *b"\x7fELF"
        || matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xbe, 0xba, 0xfe, 0xca]
                | [0xca, 0xfe, 0xba, 0xbf]
                | [0xbf, 0xba, 0xfe, 0xca]
        )
}

fn install_binary(source: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let source = std::fs::canonicalize(source).map_err(|e| format!("解析编译产物失败: {e}"))?;
    let target = std::fs::canonicalize(target).map_err(|e| format!("解析安装目标失败: {e}"))?;
    if source == target {
        return Ok(());
    }
    let target_meta =
        std::fs::metadata(&target).map_err(|e| format!("读取安装目标权限失败: {e}"))?;
    let parent = target
        .parent()
        .ok_or_else(|| "安装目标没有父目录".to_string())?;
    let temp = parent.join(format!(
        ".rumi-update-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| format!("读取系统时间失败: {e}"))?
            .as_nanos()
    ));
    let result = (|| -> Result<(), String> {
        let mut input = std::fs::File::open(&source).map_err(|e| e.to_string())?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
        output
            .set_permissions(target_meta.permissions())
            .map_err(|e| e.to_string())?;
        output
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::fs::metadata(&source)
                        .and_then(|meta| meta.modified())
                        .map_err(|e| e.to_string())?,
                ),
            )
            .map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|e| format!("原子替换 {} 失败: {e}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use crate::test_util::scratch;

    fn hub_meta(data: &Path, binary: &Path, pid: u32, port: u16, build: &str) {
        let meta = crate::cli::HubMeta {
            pid,
            exe: binary.display().to_string(),
            build: build.into(),
            launch: Some(crate::cli::HubLaunch {
                host: "127.0.0.1".into(),
                port,
                http_port: 0,
                http_allow_ips: Vec::new(),
                token_file: Some(data.join("hub.token")),
            }),
        };
        std::fs::write(data.join("hub.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    }

    #[test]
    fn unchanged_hub_is_not_restarted_and_older_binary_cannot_downgrade_it() {
        let dir = scratch();
        let binary = dir.join("rumi");
        native_binary(&binary, b"current");
        let build = crate::cli::exe_build(&binary).unwrap();
        hub_meta(&dir, &binary, u32::MAX, 8787, &build);
        assert_eq!(request_hub(&binary, &dir, None).unwrap(), "无需");
        hub_meta(&dir, &binary, u32::MAX, 8787, "999999999999999+1");
        assert_eq!(request_hub(&binary, &dir, None).unwrap(), "无需");
        assert!(!dir.join("reload.log").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn port_18787_and_its_data_directory_are_always_skipped() {
        let dir = scratch();
        let binary = dir.join("rumi");
        native_binary(&binary, b"new");
        hub_meta(&dir, &binary, u32::MAX, 18787, "1+1");
        assert!(request_hub(&binary, &dir, None).unwrap().contains("跳过"));
        assert!(crate::cli::reload_hub_force("127.0.0.1", 18787, "", &dir)
            .await
            .unwrap_err()
            .contains("受保护"));
        hub_meta(&dir, &binary, u32::MAX, 8787, "1+1");
        std::fs::write(dir.join("prefer-hub.json"), r#"{"port":18787}"#).unwrap();
        assert!(request_hub(&binary, &dir, None).unwrap().contains("跳过"));
        assert!(crate::cli::reload_hub_force("127.0.0.1", 8787, "", &dir)
            .await
            .unwrap_err()
            .contains("受保护"));
        assert!(!dir.join("reload.log").exists());
        assert!(protected_hub(&dir.join("18787"), 8787));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn installing_same_build_preserves_version_stamp_and_does_not_notify_tui() {
        let dir = scratch();
        let source = dir.join("source");
        let target = dir.join("target");
        native_binary(&source, b"new");
        native_binary(&target, b"old");
        let time = std::fs::metadata(&source).unwrap().modified().unwrap();
        install_binary(&source, &target).unwrap();
        assert_eq!(
            crate::cli::exe_build(&source),
            crate::cli::exe_build(&target)
        );
        assert!(!newer_binary(&target, time));
        assert!(newer_binary(&target, std::time::UNIX_EPOCH));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn fictional_old_hub_is_deferred_until_running_finishes_but_queued_does_not_block() {
        let dir = scratch();
        let binary = dir.join("fiction-rumi");
        native_binary(&binary, b"new");
        let old_pid = std::process::id();
        hub_meta(&dir, &binary, old_pid, 8787, "1+1");
        let now = crate::protocol::now_ms();
        crate::jobs::persist(&dir, "fiction-running", "a", "b", "inflight", "", "", now);
        crate::jobs::persist(
            &dir,
            "fiction-waiting-device",
            "a",
            "b",
            "queued",
            "",
            "",
            now,
        );
        assert_eq!(crate::cli::active_running_jobs(&dir), 1);
        let waiting = wait_until_idle(&dir, old_pid, "1+1", &binary);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(crate::cli::read_hub_meta(&dir).unwrap().pid, old_pid);
        crate::jobs::persist(&dir, "fiction-running", "a", "b", "done", "", "", now + 1);
        assert_eq!(crate::cli::active_running_jobs(&dir), 0);
        let launch = tokio::time::timeout(Duration::from_secs(2), &mut waiting)
            .await
            .expect("must resume without another reload request")
            .unwrap()
            .unwrap();
        assert_eq!(launch.port, 8787);
        assert_eq!(launch.token_file, Some(dir.join("hub.token")));
        hub_meta(
            &dir,
            &binary,
            old_pid,
            8787,
            &crate::cli::exe_build(&binary).unwrap(),
        );
        assert!(wait_until_idle(&dir, old_pid, "1+1", &binary)
            .await
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn native_binary(path: &std::path::Path, marker: &[u8]) {
        std::fs::write(path, [b"\x7fELF".as_slice(), marker].concat()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn install_target_follows_path_symlink_to_binary() {
        let dir = scratch();
        let current = dir.join("current");
        let installed = dir.join("installed");
        let link = dir.join("bin").join("rumi");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        native_binary(&current, b"current");
        native_binary(&installed, b"installed");
        std::os::unix::fs::symlink(&installed, &link).unwrap();

        assert_eq!(
            resolve_install_target(
                &current,
                Some(link.parent().unwrap().as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &current,
            )
            .unwrap(),
            std::fs::canonicalize(&installed).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_target_uses_path_binary_and_current_build_binary() {
        let dir = scratch();
        let current = dir.join("current");
        let build = dir.join("build");
        let entry_dir = dir.join("bin");
        std::fs::create_dir_all(&entry_dir).unwrap();
        let entry = entry_dir.join("rumi");
        native_binary(&current, b"current");
        native_binary(&build, b"build");
        native_binary(&entry, b"path");

        assert_eq!(
            resolve_install_target(
                &current,
                Some(entry_dir.as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&entry).unwrap()
        );
        assert_eq!(
            resolve_install_target(
                &build,
                Some(std::ffi::OsStr::new("")),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&build).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrapper_path_keeps_running_build_target() {
        let dir = scratch();
        let current = dir.join("current");
        let build = dir.join("build");
        let wrapper_dir = dir.join("bin");
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        native_binary(&current, b"current");
        native_binary(&build, b"build");
        std::fs::write(
            wrapper_dir.join("rumi"),
            b"#!/bin/sh\nexec /workspace/target/release/rumi\n",
        )
        .unwrap();
        std::fs::set_permissions(
            wrapper_dir.join("rumi"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        assert_eq!(
            resolve_install_target(
                &build,
                Some(wrapper_dir.as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&build).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_replaces_path_binary_with_compiled_binary() {
        let dir = scratch();
        let source = dir.join("build");
        let target = dir.join("installed");
        native_binary(&source, b"new");
        native_binary(&target, b"old");
        install_binary(&source, &target).unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            std::fs::read(&source).unwrap()
        );
        assert!(is_native_binary(&target));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
