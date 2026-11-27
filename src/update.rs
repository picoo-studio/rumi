//! Shared CLI/TUI update and deferred activation.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RUMI_BIN_NAME: &str = "rumi";
fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Attempts {
    #[serde(default)]
    attempted: std::collections::BTreeSet<String>,
    pub sha: String,
    pub state: String,
    pub error: String,
}

fn read_attempts(dir: &Path) -> Result<Attempts, String> {
    match std::fs::read(dir.join("rumi-update.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Attempts::default()),
        Err(error) => Err(format!("读取更新记录失败：{error}")),
    }
}

pub(crate) fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let pending = path.with_extension("pending");
    std::fs::write(&pending, bytes)
        .and_then(|_| std::fs::rename(&pending, path))
        .map_err(|error| format!("保存更新状态失败：{error}"))
}

struct FileLock(std::fs::File);

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, String> {
        Self::wait(path, Duration::ZERO)
    }

    fn wait(path: &Path, wait: Duration) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(|error| error.to_string())?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(format!("无法取得更新锁：{error}")),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Explicit unlock also releases a lock briefly inherited by a concurrently spawned child.
        if let Err(error) = self.0.unlock() {
            crate::log_err_here(&format!("释放更新锁失败：{error}"));
        }
    }
}

fn storage(repo: &Path) -> Result<PathBuf, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(repo)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("无法确定主仓更新状态目录".into());
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

pub(crate) fn update_snapshot(repo: &Path) -> Result<Attempts, String> {
    read_attempts(&storage(repo)?)
}

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    &sha[..end]
}

fn interrupted_error() -> &'static str {
    "更新中断"
}

fn is_retryable_interrupt(state: &Attempts, sha: &str) -> bool {
    state.sha == sha
        && (state.state == "updating"
            || (state.state == "failed" && state.error == interrupted_error()))
}

fn skip_failed_attempt(sha: &str, state: &Attempts) -> String {
    let reason = if state.error.trim().is_empty() {
        "原因未记录".to_string()
    } else {
        state.error.clone()
    };
    let status = if state.state.trim().is_empty() {
        "unknown"
    } else {
        state.state.as_str()
    };
    format!(
        "同 SHA ({}) 已尝试失败，跳过：状态 {status}，{reason}",
        short_sha(sha)
    )
}

struct UpdateInterruptGuard<'a> {
    dir: &'a Path,
    sha: &'a str,
    armed: bool,
}

impl UpdateInterruptGuard<'_> {
    fn arm<'a>(dir: &'a Path, sha: &'a str) -> UpdateInterruptGuard<'a> {
        UpdateInterruptGuard {
            dir,
            sha,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UpdateInterruptGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let Ok(mut state) = read_attempts(self.dir) else {
            return;
        };
        if state.sha != self.sha || state.state != "updating" {
            return;
        }
        state.state = "failed".into();
        state.error = interrupted_error().into();
        if let Err(error) = write_json(&self.dir.join("rumi-update.json"), &state) {
            crate::log_err_here(&format!("记录更新中断失败：{error}"));
        }
    }
}

fn attempt_once(
    dir: &Path,
    sha: &str,
    action: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if !valid_sha(sha) {
        return Err("目标 SHA 无效".into());
    }
    let _lock = FileLock::acquire(&dir.join("rumi-update.lock"))?;
    let mut state = read_attempts(dir)?;
    if !state.attempted.insert(sha.into()) {
        if state.sha == sha && matches!(state.state.as_str(), "waiting" | "updated") {
            return Ok(format!("同 SHA 已构建：{}", state.state));
        }
        if !is_retryable_interrupt(&state, sha) {
            return Err(skip_failed_attempt(sha, &state));
        }
    }
    state.sha = sha.into();
    state.state = "updating".into();
    state.error.clear();
    write_json(&dir.join("rumi-update.json"), &state)?;
    let mut guard = UpdateInterruptGuard::arm(dir, sha);
    let result = action();
    state.state = if result.is_ok() { "waiting" } else { "failed" }.into();
    state.error = result.as_ref().err().cloned().unwrap_or_default();
    write_json(&dir.join("rumi-update.json"), &state)?;
    guard.disarm();
    result
}

pub(crate) fn run() -> Result<String, String> {
    run_at(&crate::cli::data_dir(None))
}

pub(crate) fn run_at(data: &Path) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    run_target(
        data,
        &crate::client::device::resolved_update_repo(&cwd),
        None,
    )
}

pub(crate) fn run_target(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
) -> Result<String, String> {
    run_checked_target(
        data,
        cwd,
        expected,
        crate::client::device::origin_main_sha,
        build_and_activate,
    )
}

fn run_checked_target(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
    sha_query: impl FnOnce(&Path) -> Result<String, String>,
    action: impl FnOnce(&Path, &Path, &str) -> Result<String, String>,
) -> Result<String, String> {
    if protected_data_dir(data)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == 18787)
    {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    clear_activation_request(data)?;
    let repo = crate::client::device::primary_repo(cwd)?;
    let sha = sha_query(&repo)?;
    if expected.is_some_and(|expected| expected != sha) {
        return Err("主线已变化".into());
    }
    attempt_once(&storage(&repo)?, &sha, || action(data, &repo, &sha))
}

fn clear_activation_request(data: &Path) -> Result<(), String> {
    match std::fs::remove_file(data.join("update-activate.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理启用请求失败：{error}")),
    }
}

fn build_and_activate(data: &Path, repo: &Path, sha: &str) -> Result<String, String> {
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
    request_activation(binary, data, repo, sha)?;
    Ok(format!(
        "HEAD={head} 二进制={} runner/hub=延后（任务结束并排空后重启）",
        deployment
            .release
            .version
            .as_deref()
            .ok_or("缺少二进制版本")?,
    ))
}

fn activation_target(data: &Path) -> Result<Option<String>, String> {
    match std::fs::read(data.join("update-activate.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn activation_pending(data: &Path) -> Result<bool, String> {
    Ok(activation_target(data)?.is_some_and(|target| {
        !crate::client::device::runtime_matches_target(env!("RUMI_BUILD_COMMIT"), &target)
    }))
}

pub(crate) fn write_drain_receipt(data: &Path) -> Result<(), String> {
    let pid = std::process::id();
    let target = activation_target(data)?.ok_or("缺少启用目标")?;
    std::fs::create_dir_all(data.join("runtime")).map_err(|error| error.to_string())?;
    write_json(
        &data.join("runtime").join(format!("{pid}.update-ready")),
        &(crate::device_state::process_start(pid)?, target),
    )
}

pub(crate) struct DrainReceipt(PathBuf);

impl DrainReceipt {
    pub(crate) fn new(data: &Path) -> Result<Self, String> {
        let receipt = Self(
            data.join("runtime")
                .join(format!("{}.update-ready", std::process::id())),
        );
        match std::fs::remove_file(&receipt.0) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("清理旧排空回执失败：{error}")),
        }
        Ok(receipt)
    }
}

impl Drop for DrainReceipt {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::log_err_here(&format!("清理排空回执失败：{error}"));
            }
        }
    }
}

fn runner_drained(
    data: &Path,
    process: &crate::client::device::RuntimeProcessInfo,
) -> Result<bool, String> {
    let bytes = match std::fs::read(
        data.join("runtime")
            .join(format!("{}.update-ready", process.pid)),
    ) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("读取排空回执失败：{error}")),
    };
    let (start, sha): (String, String) =
        serde_json::from_slice(&bytes).map_err(|error| format!("排空回执无效：{error}"))?;
    Ok(start == process.started_at && activation_target(data)?.as_deref() == Some(&sha))
}

fn activation_idle(
    data: &Path,
    processes: &[crate::client::device::RuntimeProcessInfo],
) -> Result<bool, String> {
    if crate::cli::active_running_jobs(data) != 0 {
        return Ok(false);
    }
    for process in processes {
        if !runner_drained(data, process)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn request_activation(binary: &Path, data: &Path, repo: &Path, sha: &str) -> Result<(), String> {
    if !valid_sha(sha) {
        return Err("启用目标必须是完整 SHA".into());
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("reload.log"))
        .map_err(|error| error.to_string())?;
    write_json(&data.join("update-activate.json"), &sha)?;
    let mut command = Command::new(binary);
    command
        .arg("__activate-update")
        .arg(data)
        .arg(repo)
        .arg(sha)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            std::fs::remove_file(data.join("update-activate.json"))
                .map_err(|cleanup| format!("启动延后启用失败：{error}；清理请求失败：{cleanup}"))?;
            return Err(format!("启动延后启用失败：{error}"));
        }
    };
    let started = (|| {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(data.join("activation.lock"))
            .map_err(|error| error.to_string())?;
        for _ in 0..40 {
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                return Err(format!("延后启用提前退出：{status}，详见 reload.log"));
            }
            match lock.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
                Err(error) => return Err(format!("核对启用锁失败：{error}")),
                Ok(()) => lock.unlock().map_err(|error| error.to_string())?,
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("延后启用未在 2 秒内就绪".into())
    })();
    if let Err(error) = started {
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            child.kill().map_err(|error| error.to_string())?;
        }
        child.wait().map_err(|error| error.to_string())?;
        std::fs::remove_file(data.join("update-activate.json"))
            .map_err(|cleanup| format!("{error}；清理请求失败：{cleanup}"))?;
        return Err(error);
    }
    std::thread::spawn(move || {
        if let Err(error) = child.wait().and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(status.to_string()))
            }
        }) {
            crate::log_err_here(&format!("延后启用失败：{error}"));
        }
    });
    Ok(())
}

pub(crate) async fn activation_worker(args: &[String]) -> Result<(), String> {
    if args.len() != 3 || !valid_sha(&args[2]) {
        return Err("无效启用参数".into());
    }
    if !crate::client::device::runtime_matches_target(env!("RUMI_BUILD_COMMIT"), &args[2]) {
        return Err("启用进程与目标 SHA 不一致".into());
    }
    let data = Path::new(&args[0]);
    if protected_data_dir(data)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == 18787)
    {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    let _lock = FileLock::acquire(&data.join("activation.lock"))?;
    let repo = Path::new(&args[1]);
    let binary = std::env::current_exe().map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(86400);
    let result = activate_when_idle(data, repo, &binary, &args[2], deadline).await;
    let dir = storage(repo)?;
    let _update_lock = FileLock::wait(&dir.join("rumi-update.lock"), Duration::from_secs(10))?;
    let mut state = read_attempts(&dir)?;
    if state.sha == args[2] {
        state.state = if result.is_ok() { "updated" } else { "failed" }.into();
        state.error = result.as_ref().err().cloned().unwrap_or_default();
        write_json(&dir.join("rumi-update.json"), &state)?;
    }
    if activation_target(data)?.as_deref() == Some(&args[2]) {
        std::fs::remove_file(data.join("update-activate.json"))
            .map_err(|error| format!("清理启用请求失败：{error}"))?;
    }
    result.map(|_| ())
}

async fn activate_when_idle(
    data: &Path,
    repo: &Path,
    binary: &Path,
    sha: &str,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    loop {
        if activation_target(data)?.as_deref() != Some(sha) {
            return Err("启用目标已变化，未重启".into());
        }
        let deployment = crate::device_state::collect_at(data, repo);
        if !crate::client::device::runtime_matches_target(
            deployment.release.sha.as_deref().unwrap_or(""),
            sha,
        ) {
            return Err("release 已变化，未重启".into());
        }
        let processes: Vec<_> = crate::client::device::collect_runtime_processes(data)?
            .into_iter()
            .filter(|process| crate::cli::update_runner_candidate(process, data))
            .filter(|process| {
                deployment.processes.iter().any(|row| {
                    row.pid == process.pid && deployment.needs_restart(row) == Some(true)
                })
            })
            .collect();
        if activation_idle(data, &processes)? {
            crate::cli::restart_outdated_runners(&processes, binary, &deployment)?;
            let hub = request_hub(binary, data, None)?;
            return Ok(format!("runner 已启用；hub={hub}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("延后启用等待超过 24 小时，未重启".into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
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
            |_data, _repo, _sha| Ok("updated".into()),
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
            |_data, _repo, _sha| Ok("updated".into()),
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
            |_data, _repo, _sha| panic!("protected dir should return before update action"),
        )
        .expect_err("18787 protection should block update");
        assert_eq!(error, "18787 本地 hub 受保护，已跳过");
    }

    #[test]
    fn run_checked_target_clears_stale_activation_and_continues() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        let pending_target = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        write_json(&data.join("update-activate.json"), &pending_target)
            .expect("write pending activation");
        let queried_sha = std::cell::Cell::new(false);
        let ran_action = std::cell::Cell::new(false);
        let output = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| {
                queried_sha.set(true);
                Ok("1234567890abcdef1234567890abcdef12345678".into())
            },
            |_data, _repo, _sha| {
                ran_action.set(true);
                Ok("updated".into())
            },
        )
        .expect("stale activation should be cleared before updating");
        assert_eq!(output, "updated");
        assert!(queried_sha.get(), "sha query should run after clearing stale flag");
        assert!(ran_action.get(), "update action should run after clearing stale flag");
        assert!(
            !data.join("update-activate.json").exists(),
            "stale activation flag should be removed",
        );
    }

    #[test]
    fn run_checked_target_clears_broken_activation_flag_and_continues() {
        let repo = setup_repo();
        let data = repo.join(".rumi-data");
        std::fs::create_dir_all(&data).expect("create data dir");
        std::fs::write(data.join("update-activate.json"), b"not-json")
            .expect("write broken activation flag");
        let queried_sha = std::cell::Cell::new(false);
        let ran_action = std::cell::Cell::new(false);
        let output = run_checked_target(
            &data,
            &repo,
            None,
            |_repo| {
                queried_sha.set(true);
                Ok("1234567890abcdef1234567890abcdef12345678".into())
            },
            |_data, _repo, _sha| {
                ran_action.set(true);
                Ok("updated".into())
            },
        )
        .expect("broken activation flag should be cleared before updating");
        assert_eq!(output, "updated");
        assert!(queried_sha.get(), "sha query should run after clearing broken flag");
        assert!(ran_action.get(), "update action should run after clearing broken flag");
        assert!(
            !data.join("update-activate.json").exists(),
            "broken activation flag should be removed",
        );
    }

    fn sample_sha(seed: u8) -> String {
        format!("{seed:x}").repeat(40)[..40].to_string()
    }

    fn write_attempts(dir: &Path, sha: &str, status: &str, error: &str) {
        let mut state = Attempts::default();
        state.attempted.insert(sha.to_string());
        state.sha = sha.to_string();
        state.state = status.to_string();
        state.error = error.to_string();
        write_json(&dir.join("rumi-update.json"), &state).expect("write attempts");
    }

    #[test]
    fn attempt_once_retries_same_sha_left_updating() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xb);
        write_attempts(&dir, &sha, "updating", "");
        let output =
            attempt_once(&dir, &sha, || Ok("retried".into())).expect("retry stale updating");
        assert_eq!(output, "retried");
        let state = read_attempts(&dir).expect("read attempts");
        assert_eq!(state.sha, sha);
        assert_eq!(state.state, "waiting");
        assert!(state.error.is_empty());
    }

    #[test]
    fn attempt_once_retries_same_sha_recorded_as_interrupted() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xc);
        write_attempts(&dir, &sha, "failed", interrupted_error());
        let output =
            attempt_once(&dir, &sha, || Ok("resumed".into())).expect("retry interrupted failure");
        assert_eq!(output, "resumed");
        let state = read_attempts(&dir).expect("read attempts");
        assert_eq!(state.state, "waiting");
        assert!(state.error.is_empty());
    }

    #[test]
    fn attempt_once_records_interrupt_when_action_unwinds() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xd);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = attempt_once(&dir, &sha, || panic!("simulated unwind"));
        }));
        assert!(panicked.is_err(), "action should unwind");
        let state = read_attempts(&dir).expect("read attempts");
        assert_eq!(state.sha, sha);
        assert_eq!(state.state, "failed");
        assert_eq!(state.error, interrupted_error());
        assert!(state.attempted.contains(&sha));
    }

    #[test]
    fn attempt_once_skips_real_failure_with_sha_state_and_reason() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xe);
        let reason = "工作区不干净，跳过更新";
        let first =
            attempt_once(&dir, &sha, || Err(reason.into())).expect_err("first attempt fails");
        assert_eq!(first, reason);
        let skipped = attempt_once(&dir, &sha, || {
            panic!("real failure should be skipped, not retried")
        })
        .expect_err("second attempt skips");
        assert_eq!(
            skipped,
            format!(
                "同 SHA ({}) 已尝试失败，跳过：状态 failed，{reason}",
                short_sha(&sha)
            )
        );
    }

    #[test]
    fn attempt_once_skip_message_uses_placeholder_when_reason_missing() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xf);
        write_attempts(&dir, &sha, "failed", "   ");
        let skipped = attempt_once(&dir, &sha, || {
            panic!("empty failure reason should still skip")
        })
        .expect_err("skip empty reason");
        assert_eq!(
            skipped,
            format!(
                "同 SHA ({}) 已尝试失败，跳过：状态 failed，原因未记录",
                short_sha(&sha)
            )
        );
        assert!(!skipped.ends_with('：'));
    }

    #[test]
    fn attempt_once_reports_existing_build_for_waiting_or_updated() {
        let dir = crate::test_util::scratch();
        let sha = sample_sha(0xa);
        write_attempts(&dir, &sha, "waiting", "");
        let waiting = attempt_once(&dir, &sha, || {
            panic!("successful waiting state should not rebuild")
        })
        .expect("already built waiting");
        assert_eq!(waiting, "同 SHA 已构建：waiting");
        write_attempts(&dir, &sha, "updated", "");
        let updated = attempt_once(&dir, &sha, || {
            panic!("successful updated state should not rebuild")
        })
        .expect("already built updated");
        assert_eq!(updated, "同 SHA 已构建：updated");
    }
}
