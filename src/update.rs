//! Shared CLI/TUI update and reload helpers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RUMI_BIN_NAME: &str = "rumi";

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    &sha[..end]
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UpdateOptions {
    pub restart: bool,
}

pub(crate) fn run() -> Result<String, String> {
    run_with_options(UpdateOptions::default())
}

pub(crate) fn run_with_options(options: UpdateOptions) -> Result<String, String> {
    run_at_with_options(&crate::cli::data_dir(None), options)
}

pub(crate) fn run_at(data: &Path) -> Result<String, String> {
    run_at_with_options(data, UpdateOptions::default())
}

pub(crate) fn run_at_with_options(data: &Path, options: UpdateOptions) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    run_target_with_options(
        data,
        &crate::client::device::resolved_update_repo(&cwd),
        None,
        options,
    )
}

pub(crate) fn run_target(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
) -> Result<String, String> {
    run_target_with_options(data, cwd, expected, UpdateOptions::default())
}

pub(crate) fn run_target_with_options(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
    options: UpdateOptions,
) -> Result<String, String> {
    run_checked_target(
        data,
        cwd,
        expected,
        crate::client::device::origin_main_sha,
        build_and_install,
        options,
    )
}

fn run_checked_target(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
    sha_query: impl FnOnce(&Path) -> Result<String, String>,
    action: impl FnOnce(&Path, &Path, &str, UpdateOptions) -> Result<String, String>,
    options: UpdateOptions,
) -> Result<String, String> {
    if protected_data_dir(data)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == 18787)
    {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    let repo = crate::client::device::primary_repo(cwd)?;
    cleanup_legacy_update_state(data, &repo);
    let sha = sha_query(&repo)?;
    if expected.is_some_and(|expected| expected != sha) {
        return Err("主线已变化".into());
    }
    action(data, &repo, &sha, options)
}

fn git_common_dir(repo: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(repo)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty()).then_some(PathBuf::from(path))
}

fn cleanup_legacy_update_state(data: &Path, repo: &Path) {
    let stale_files = [
        data.join("update-activate.json"),
        data.join("activation.lock"),
        data.join("rumi-update.json"),
    ];
    for path in stale_files {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => crate::log_err_here(&format!(
                "清理旧更新状态失败（{}）：{error}",
                path.display()
            )),
        }
    }
    if let Some(storage) = git_common_dir(repo) {
        for path in [
            storage.join("rumi-update.json"),
            storage.join("rumi-update.lock"),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => crate::log_err_here(&format!(
                    "清理主仓旧更新状态失败（{}）：{error}",
                    path.display()
                )),
            }
        }
    }
    let runtime = data.join("runtime");
    if let Ok(entries) = std::fs::read_dir(&runtime) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".update-ready"))
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn reload_hub_force_now(port: u16, token: &str, data: &Path) -> Result<bool, String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return tokio::task::block_in_place(|| {
            handle.block_on(crate::cli::reload_hub_force("127.0.0.1", port, token, data))
        });
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(crate::cli::reload_hub_force("127.0.0.1", port, token, data))
}

fn hub_restart_token(meta: &crate::cli::HubMeta, data: &Path) -> Result<String, String> {
    let Some(launch) = &meta.launch else {
        return Ok(String::new());
    };
    if let Some(path) = &launch.token_file {
        return std::fs::read_to_string(path).map_err(|e| format!("读取 hub token 文件失败：{e}"));
    }
    let processes = crate::client::device::collect_runtime_processes(data)?;
    let process = processes
        .iter()
        .find(|process| process.pid == meta.pid && process.role == "hub")
        .ok_or("hub.json PID 不属于本机 hub，未重启")?;
    let tokens = crate::cli::split_command_tokens(&process.command);
    Ok(crate::cli::command_option(&tokens, "--token").unwrap_or_default())
}

fn restart_outdated_hub(data: &Path, binary: &Path) -> Result<String, String> {
    let Some(meta) = crate::cli::read_hub_meta(data) else {
        return Ok("无需（非本机 hub）".into());
    };
    let Some(launch) = &meta.launch else {
        return Ok("无需（缺少启动配置）".into());
    };
    if protected_hub(data, launch.port) {
        return Ok("无需（受保护或 18787，已跳过）".into());
    }
    match hub_action(data, &meta, binary)? {
        HubAction::Skip => Ok("无需（受保护或缺少启动配置，已跳过）".into()),
        HubAction::Unchanged => Ok("无需".into()),
        HubAction::Deferred => {
            let token = hub_restart_token(&meta, data)?;
            if reload_hub_force_now(launch.port, &token, data)? {
                Ok("已重启".into())
            } else {
                Err("hub 仍有运行任务，未重启".into())
            }
        }
    }
}

fn build_and_install(
    data: &Path,
    repo: &Path,
    sha: &str,
    options: UpdateOptions,
) -> Result<String, String> {
    crate::client::device::run_origin_update(repo, sha)?;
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
    let release_sha = deployment
        .release
        .sha
        .as_deref()
        .ok_or("缺少 release sha")?;
    if !crate::client::device::runtime_matches_target(release_sha, head) {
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
    let mut message = format!("已安装新版本（{}），重启后生效", short_sha(sha));
    if options.restart {
        let processes = crate::client::device::collect_runtime_processes(data)?;
        let restarted = crate::cli::restart_outdated_runners(&processes, binary, &deployment)?;
        let hub = restart_outdated_hub(data, binary)?;
        message = format!(
            "已安装新版本（{}），runner 重启 {} 个，hub={hub}",
            short_sha(sha),
            restarted.len()
        );
    }
    Ok(message)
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

    fn setup_repo() -> std::path::PathBuf {
        let root = crate::test_util::scratch();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "test"]);
        std::fs::write(repo.join("README.md"), "ok\n").expect("write readme");
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);
        repo
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .expect("run git");
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn run_checked_target_updates_without_ci_gate() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let output = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| Ok("1234567890abcdef1234567890abcdef12345678".into()),
            |_data, _repo, _sha, _options| Ok("updated".into()),
            UpdateOptions::default(),
        )
        .expect("run checked target");
        assert_eq!(output, "updated");
    }

    #[test]
    fn run_checked_target_rejects_expected_sha_mismatch_without_ci_prefix() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let error = run_checked_target(
            &data,
            &repo,
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            |_repo| Ok("1234567890abcdef1234567890abcdef12345678".into()),
            |_data, _repo, _sha, _options| Ok("updated".into()),
            UpdateOptions::default(),
        )
        .expect_err("expected sha mismatch should fail");
        assert_eq!(error, "主线已变化");
        assert!(!error.contains("ci_"));
    }

    #[test]
    fn run_checked_target_keeps_18787_protection() {
        let repo = setup_repo();
        let data = repo.join("18787").join("data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let error = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| panic!("protected dir should return before querying origin sha"),
            |_data, _repo, _sha, _options| {
                panic!("protected dir should return before update action")
            },
            UpdateOptions::default(),
        )
        .expect_err("18787 protection should block update");
        assert_eq!(error, "18787 本地 hub 受保护，已跳过");
    }

    #[test]
    fn install_binary_atomically_replaces_and_cleans_temp_file() {
        let dir = crate::test_util::scratch();
        let source = dir.join("source");
        let target = dir.join("target");
        std::fs::write(&source, b"new-binary").expect("write source");
        std::fs::write(&target, b"old").expect("write target");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                .expect("set target permissions");
        }
        install_binary(&source, &target).expect("install succeeds");
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"new-binary".to_vec()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target)
                    .expect("target metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".rumi-update-"))
            .collect();
        assert!(leftovers.is_empty(), "left temp files: {leftovers:?}");
    }

    #[test]
    fn install_binary_same_source_and_target_is_noop_success() {
        let dir = crate::test_util::scratch();
        let target = dir.join("target");
        std::fs::write(&target, b"same").expect("write target");
        install_binary(&target, &target).expect("same file should be no-op");
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"same".to_vec()
        );
    }

    #[test]
    fn run_checked_target_does_not_skip_same_sha() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let calls = std::cell::Cell::new(0usize);
        for _ in 0..2 {
            let output = run_checked_target(
                &data,
                &repo,
                None,
                |_repo| Ok("1234567890abcdef1234567890abcdef12345678".into()),
                |_data, _repo, _sha, _options| {
                    calls.set(calls.get() + 1);
                    Ok("updated".into())
                },
                UpdateOptions::default(),
            )
            .expect("explicit update should execute");
            assert_eq!(output, "updated");
        }
        assert_eq!(calls.get(), 2, "same sha should run action twice");
    }

    #[test]
    fn run_checked_target_failure_allows_direct_retry_without_blacklist() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let calls = std::cell::Cell::new(0usize);
        let first = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| Ok("1234567890abcdef1234567890abcdef12345678".into()),
            |_data, _repo, _sha, _options| {
                calls.set(calls.get() + 1);
                Err("first failure".into())
            },
            UpdateOptions::default(),
        )
        .expect_err("first update should fail");
        assert_eq!(first, "first failure");
        let second = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| Ok("1234567890abcdef1234567890abcdef12345678".into()),
            |_data, _repo, _sha, _options| {
                calls.set(calls.get() + 1);
                Ok("retry ok".into())
            },
            UpdateOptions::default(),
        )
        .expect("second update should retry directly");
        assert_eq!(second, "retry ok");
        assert_eq!(calls.get(), 2, "retry should execute action again");
        assert!(!data.join("rumi-update.json").exists());
        if let Some(storage) = git_common_dir(&repo) {
            assert!(!storage.join("rumi-update.json").exists());
        }
    }

    #[test]
    fn newer_binary_is_a_read_only_mtime_check() {
        let dir = crate::test_util::scratch();
        let path = dir.join("rumi-bin");
        std::fs::write(&path, b"bin").expect("write binary");
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .expect("mtime");
        let older = modified
            .checked_sub(std::time::Duration::from_secs(10))
            .expect("older timestamp");
        let newer = modified
            .checked_add(std::time::Duration::from_secs(10))
            .expect("newer timestamp");
        assert!(
            newer_binary(&path, older),
            "older start should see a newer binary"
        );
        assert!(
            !newer_binary(&path, newer),
            "newer start should not treat the file as newer"
        );
        assert!(!newer_binary(&path, modified), "equal mtime is not newer");
    }
}
