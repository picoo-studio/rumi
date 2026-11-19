//! Shared CLI/TUI update and deferred activation.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RUMI_BIN_NAME: &str = "rumi";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CiState {
    Green,
    Red,
    Pending,
    Blocked(String),
}

fn ci_state(sha: &str, run: &serde_json::Value) -> CiState {
    if run["head_sha"] != sha || run["head_branch"] != "main" || run["event"] != "push" {
        return CiState::Pending;
    }
    if run["status"] != "completed" {
        CiState::Pending
    } else if run["conclusion"] == "success" {
        CiState::Green
    } else if run["conclusion"].as_str().is_some_and(|conclusion| {
        matches!(
            conclusion,
            "failure" | "cancelled" | "timed_out" | "action_required" | "startup_failure" | "stale"
        )
    }) {
        CiState::Red
    } else {
        CiState::Pending
    }
}

fn gh_output(repo: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    ci_output(Command::new("gh").args(args).current_dir(repo), timeout)
}

fn ci_output(command: &mut Command, timeout: Duration) -> Result<String, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("CI 查询启动失败：{error}"))?;
    // Drain while waiting: job logs can exceed the OS pipe buffer.
    let stdout = child.stdout.take().ok_or("CI 查询缺少输出管道")?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().map_err(|error| error.to_string())?;
            child.wait().map_err(|error| error.to_string())?;
            let _ = reader.join();
            return Err(format!("CI 查询超时（上限 {} 秒）", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let bytes = reader
        .join()
        .map_err(|_| "CI 输出读取线程异常")?
        .map_err(|_| "CI 输出读取失败")?;
    if bytes.len() > 32 * 1024 * 1024 {
        return Err("CI 输出超出 32 MiB 限制".into());
    }
    if !status.success() {
        return Err(format!("CI 查询失败：{status}"));
    }
    String::from_utf8(bytes).map_err(|_| "CI 响应不是 UTF-8".into())
}

fn gh_json(repo: &Path, endpoint: &str, query: &str) -> Result<serde_json::Value, String> {
    let text = gh_output(
        repo,
        &["api", "--hostname", "github.com", endpoint, "--jq", query],
        Duration::from_secs(20),
    )?;
    serde_json::from_str(&text).map_err(|_| "CI 响应无效".into())
}

fn main_head(repo: &Path) -> Result<(String, String), String> {
    let remote = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo)
        .output()
        .map_err(|error| error.to_string())?;
    if !remote.status.success() {
        return Err("无法读取 origin".into());
    }
    let origin = github_origin(String::from_utf8_lossy(&remote.stdout).trim())?;
    let head = gh_json(repo, &format!("repos/{origin}/commits/main"), "{sha: .sha}")?;
    let sha = head["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha))
        .ok_or("CI 主线 SHA 无效")?;
    Ok((origin, sha.into()))
}

pub(crate) fn latest_ci(repo: &Path, data: &Path) -> Result<(String, CiState), String> {
    let (origin, sha) = main_head(repo)?;
    let report = (|| {
        let run = gh_json(repo, &format!(
        "repos/{origin}/actions/workflows/ci.yml/runs?branch=main&event=push&head_sha={sha}&per_page=1"
        ), ".workflow_runs[0] | {id, head_sha, head_branch, event, status, conclusion}")?;
        if ci_state(&sha, &run) == CiState::Pending {
            return Err(CiState::Pending);
        }
        if !matches!(run["conclusion"].as_str(), Some("success" | "failure")) {
            return Err(CiState::Blocked(format!(
                "ci_test_incomplete：{}",
                run["conclusion"].as_str().unwrap_or("unknown")
            )));
        }
        let id = run["id"]
            .as_u64()
            .ok_or_else(|| CiState::Blocked("CI run id 无效".into()))?;
        let jobs = gh_json(
            repo,
            &format!("repos/{origin}/actions/runs/{id}/jobs?per_page=100"),
            "{total_count, jobs: [.jobs[] | {id, name, status, conclusion, steps}]}",
        )?;
        let rows = jobs["jobs"].as_array().ok_or("CI jobs 响应无效")?;
        if jobs["total_count"].as_u64() != Some(rows.len() as u64) || rows.len() != 1 {
            return Err(CiState::Blocked(
                "ci_test_incomplete：CI job 结构已变化".into(),
            ));
        }
        let job = &rows[0];
        let endpoint = format!(
            "repos/{origin}/actions/jobs/{}/logs",
            job["id"].as_u64().ok_or("CI job id 无效")?
        );
        validate_ci_job(job)?;
        let log = gh_output(
            repo,
            &[
                "api",
                "--hostname",
                "github.com",
                "--allow-escape-sequences",
                &endpoint,
            ],
            // Log downloads redirect to blob storage and can be much slower than metadata.
            Duration::from_secs(120),
        )?;
        let report = ci_report_from_log(&log)?;
        let test_succeeded = job["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .any(|step| step["name"] == "Test" && step["conclusion"] == "success")
        });
        if test_succeeded != report.failures.is_empty() {
            return Err(CiState::Blocked(
                "ci_test_incomplete：测试结论与失败集合不一致".into(),
            ));
        }
        Ok(report)
    })();
    let ci = crate::device_state::record_ci(data, &sha, report)?;
    Ok((sha, ci))
}

impl From<&str> for CiState {
    fn from(error: &str) -> Self {
        Self::Blocked(format!("ci_pending：{error}"))
    }
}

impl From<String> for CiState {
    fn from(error: String) -> Self {
        Self::from(error.as_str())
    }
}

fn validate_ci_job(job: &serde_json::Value) -> Result<(), CiState> {
    if job["status"] != "completed" {
        return Err(CiState::Pending);
    }
    let steps = job["steps"].as_array().ok_or("CI steps 响应无效")?;
    let build = steps.iter().find(|step| step["name"] == "Build");
    if !build.is_some_and(|step| step["status"] == "completed" && step["conclusion"] == "success") {
        return Err(CiState::Blocked("ci_build_failed：编译未通过".into()));
    }
    let test = steps.iter().find(|step| step["name"] == "Test");
    if !test.is_some_and(|step| {
        step["status"] == "completed"
            && matches!(step["conclusion"].as_str(), Some("success" | "failure"))
    }) || !matches!(job["conclusion"].as_str(), Some("success" | "failure"))
    {
        return Err(CiState::Blocked(
            "ci_test_incomplete：测试超时、取消或未正常结束".into(),
        ));
    }
    if steps
        .iter()
        .any(|step| step["name"] != "Test" && step["conclusion"] == "failure")
    {
        return Err(CiState::Blocked("ci_job_failed：非测试步骤失败".into()));
    }
    Ok(())
}

fn ci_report_from_log(log: &str) -> Result<crate::device_state::CiReport, CiState> {
    let mut failures = std::collections::BTreeSet::new();
    let mut block = std::collections::BTreeSet::new();
    let mut summaries = 0;
    let mut in_failures = false;
    let mut incomplete = false;
    let mut compile_failed = false;
    for line in log.lines() {
        // Actions job logs prefix each line with an RFC3339 timestamp.
        let text = line
            .split_once(' ')
            .map(|(_, text)| text)
            .unwrap_or(line)
            .trim();
        if text == "failures:" {
            block.clear();
            in_failures = true;
        } else if let Some(summary) = text.strip_prefix("test result: ") {
            let (outcome, counts) = summary.split_once(". ").ok_or("CI 测试摘要无效")?;
            let count = |suffix: &str| {
                counts.split(';').find_map(|part| {
                    part.trim()
                        .strip_suffix(suffix)
                        .and_then(|value| value.parse::<usize>().ok())
                })
            };
            let failed = count(" failed").ok_or("CI 缺少失败计数")?;
            if !matches!(outcome, "ok" | "FAILED")
                || !counts.contains("finished in ")
                || (outcome == "ok") != (failed == 0)
                || block.len() != failed
            {
                return Err(CiState::Blocked(
                    "ci_test_incomplete：测试失败集合不完整".into(),
                ));
            }
            summaries += 1;
            failures.append(&mut block);
            in_failures = false;
            incomplete = false;
        } else if in_failures && !text.is_empty() && !text.chars().any(char::is_control) {
            block.insert(text.to_string());
        } else if text.starts_with("Running ") || text.starts_with("Doc-tests ") {
            // A later test binary or compiler failure must not reuse an earlier summary.
            incomplete = true;
        } else if (text.starts_with("error:") || text.starts_with("error["))
            && !text.starts_with("error: test failed, to rerun pass")
        {
            compile_failed = true;
        }
    }
    if summaries == 0 || incomplete || compile_failed || !block.is_empty() || in_failures {
        return Err(CiState::Blocked(
            "ci_test_incomplete：缺少正常测试结束摘要".into(),
        ));
    }
    Ok(crate::device_state::CiReport { failures })
}

fn latest_hub_ci(data: &Path, repo: &Path) -> Result<(String, CiState), String> {
    let (_, sha) = main_head(repo)?;
    hub_ci_for_sha(data, &sha)
}

fn hub_ci_for_sha(data: &Path, sha: &str) -> Result<(String, CiState), String> {
    let status = crate::agent::tools::devices::device_status(data, "")?;
    let gate: crate::device_state::CiGate = serde_json::from_value(status["ci_gate"].clone())
        .map_err(|_| "Hub 尚未提供 CI 门禁结果".to_string())?;
    if gate.sha != sha {
        return Err("Hub 尚未核对最新主线 CI".into());
    }
    Ok((sha.into(), gate.state))
}

fn github_origin(url: &str) -> Result<String, String> {
    let path = if let Some(path) = url.strip_prefix("git@github.com:") {
        path.to_owned()
    } else {
        let url = reqwest::Url::parse(url).map_err(|_| "origin 不是 GitHub 仓库")?;
        if url.host_str() != Some("github.com") || !matches!(url.scheme(), "https" | "ssh") {
            return Err("origin 不是受支持的 GitHub 仓库".into());
        }
        url.path().trim_start_matches('/').to_owned()
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        return Err("origin 仓库路径无效".into());
    }
    Ok(path.into())
}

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
        return Err(format!("同 SHA 已尝试，跳过：{}", state.error));
    }
    state.sha = sha.into();
    state.state = "updating".into();
    state.error.clear();
    write_json(&dir.join("rumi-update.json"), &state)?;
    let result = action();
    state.state = if result.is_ok() { "waiting" } else { "failed" }.into();
    state.error = result.as_ref().err().cloned().unwrap_or_default();
    write_json(&dir.join("rumi-update.json"), &state)?;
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
        |repo| latest_hub_ci(data, repo),
        build_and_activate,
    )
}

fn run_checked_target(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
    ci_query: impl FnOnce(&Path) -> Result<(String, CiState), String>,
    action: impl FnOnce(&Path, &Path, &str) -> Result<String, String>,
) -> Result<String, String> {
    if protected_data_dir(data)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == 18787)
    {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    if activation_target(data)?.is_some() {
        return Err("activation_pending：等待上一版本启用".into());
    }
    let repo = crate::client::device::primary_repo(cwd)?;
    let (sha, ci) = ci_query(&repo).map_err(|error| format!("ci_pending：{error}"))?;
    if expected.is_some_and(|expected| expected != sha) {
        return Err("ci_pending：主线已变化".into());
    }
    match ci {
        CiState::Red => return Err("ci_red".into()),
        CiState::Pending => return Err("ci_pending".into()),
        CiState::Blocked(reason) => return Err(reason),
        CiState::Green => {}
    }
    attempt_once(&storage(&repo)?, &sha, || action(data, &repo, &sha))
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
    use std::os::unix::fs::PermissionsExt;

    use crate::test_util::scratch;

    #[test]
    fn freshness_ci_output_allows_slow_download_and_drains_pipe() {
        let output = ci_output(
            Command::new("sh").args(["-c", "sleep 0.1; head -c 262144 /dev/zero"]),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(output.len(), 262144);
    }

    #[test]
    fn freshness_ci_output_still_rejects_timeout_and_command_failure() {
        let error =
            ci_output(Command::new("sleep").arg("5"), Duration::from_millis(20)).unwrap_err();
        assert!(error.starts_with("CI 查询超时"), "{error}");
        let error = ci_output(
            Command::new("sh").args(["-c", "exit 1"]),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.starts_with("CI 查询失败"), "{error}");
    }

    #[tokio::test]
    async fn freshness_manual_reads_hub_baseline_and_rejects_stale_verdict() {
        let data = scratch();
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        std::fs::write(
            data.join("prefer-hub.json"),
            serde_json::json!({"host":"127.0.0.1","port":hub.addr.port()}).to_string(),
        )
        .unwrap();
        for failures in [vec!["suite::old"], vec!["suite::old", "suite::new"]] {
            let expected = crate::device_state::record_ci(
                &data,
                "current",
                Ok(crate::device_state::CiReport {
                    failures: failures.into_iter().map(String::from).collect(),
                }),
            )
            .unwrap();
            let dir = data.clone();
            let result = tokio::task::spawn_blocking(move || hub_ci_for_sha(&dir, "current"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result, ("current".into(), expected));
        }
        let dir = data.clone();
        assert!(
            tokio::task::spawn_blocking(move || hub_ci_for_sha(&dir, "new-main"))
                .await
                .unwrap()
                .unwrap_err()
                .contains("最新主线")
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn freshness_ci_log_requires_complete_failure_list_and_finished_test_binaries() {
        let log = concat!(
            "2026-11-19T03:58:27Z      Running unittests src/lib.rs\n",
            "2026-11-19T03:58:27Z failures:\n",
            "2026-11-19T03:58:27Z ---- suite::old stdout ----\n",
            "2026-11-19T03:58:27Z error: fixture panic details\n",
            "2026-11-19T03:58:27Z failures:\n",
            "2026-11-19T03:58:27Z     suite::old\n",
            "2026-11-19T03:58:27Z test result: FAILED. 10 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s\n",
            "2026-11-19T03:58:27Z error: test failed, to rerun pass `--lib`\n",
        );
        assert_eq!(
            ci_report_from_log(log).unwrap().failures,
            std::collections::BTreeSet::from(["suite::old".into()])
        );
        for name in ["smoke", "src/lib.rs - sample (line 42)"] {
            assert_eq!(
                ci_report_from_log(&log.replace("suite::old", name))
                    .unwrap()
                    .failures,
                std::collections::BTreeSet::from([name.into()])
            );
        }
        for invalid in [
            log.replace("1 failed", "2 failed"),
            log.replace("finished in 1.00s", "still running"),
            format!("{log}2026-11-19T03:58:28Z      Running unittests src/main.rs\n"),
            format!("{log}2026-11-19T03:58:28Z error: could not compile binary\n"),
            log.replace("test result:", "missing result:"),
        ] {
            assert!(ci_report_from_log(&invalid).is_err(), "{invalid}");
        }
        let green = concat!(
            "2026-11-19T03:58:27Z      Running unittests src/lib.rs\n",
            "2026-11-19T03:58:27Z test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s\n",
            "2026-11-19T03:58:27Z      Running unittests src/main.rs\n",
            "2026-11-19T03:58:27Z test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        assert!(ci_report_from_log(green).unwrap().failures.is_empty());
    }

    #[test]
    fn freshness_ci_job_requires_build_success_and_normal_test_completion() {
        let job = serde_json::json!({
            "status":"completed","conclusion":"failure",
            "steps":[
                {"name":"Build","status":"completed","conclusion":"success"},
                {"name":"Test","status":"completed","conclusion":"failure"}
            ]
        });
        assert!(validate_ci_job(&job).is_ok());
        let mut build_failed = job.clone();
        build_failed["steps"][0]["conclusion"] = "failure".into();
        assert_eq!(
            validate_ci_job(&build_failed),
            Err(CiState::Blocked("ci_build_failed：编译未通过".into()))
        );
        for conclusion in ["timed_out", "cancelled", "skipped"] {
            let mut timed_out = job.clone();
            timed_out["steps"][1]["conclusion"] = conclusion.into();
            assert!(validate_ci_job(&timed_out).is_err());
            timed_out = job.clone();
            timed_out["conclusion"] = conclusion.into();
            assert!(validate_ci_job(&timed_out).is_err());
        }
    }

    #[test]
    fn freshness_ci_requires_exact_successful_main_push() {
        let sha = "2222222222222222222222222222222222222222";
        for (status, conclusion, expected) in [
            ("completed", "success", CiState::Green),
            ("completed", "failure", CiState::Red),
            ("in_progress", "", CiState::Pending),
            ("queued", "", CiState::Pending),
            ("completed", "cancelled", CiState::Red),
            ("completed", "", CiState::Pending),
        ] {
            let run = serde_json::json!({"head_sha":sha,"head_branch":"main",
                "event":"push","status":status,"conclusion":conclusion});
            assert_eq!(ci_state(sha, &run), expected);
            assert_eq!(ci_state("different", &run), CiState::Pending);
        }
        assert_eq!(ci_state(sha, &serde_json::Value::Null), CiState::Pending);
    }

    #[test]
    fn freshness_failed_sha_is_persisted_and_never_retried_by_shared_entry() {
        let dir = scratch();
        let sha = "2222222222222222222222222222222222222222";
        let mut calls = 0;
        assert!(attempt_once(&dir, sha, || {
            calls += 1;
            Err("build_failed".into())
        })
        .is_err());
        assert!(attempt_once(&dir, sha, || {
            calls += 1;
            Ok("must not run".into())
        })
        .is_err());
        assert_eq!(calls, 1);
        let state = read_attempts(&dir).unwrap();
        assert_eq!(state.state, "failed");
        assert_eq!(state.error, "build_failed");
        let next = attempt_once(&dir, "3333333333333333333333333333333333333333", || {
            Ok("new target".into())
        });
        assert!(next.is_ok(), "{next:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn freshness_manual_and_automatic_share_ci_and_attempt_gate_in_primary_repo() {
        let data = scratch();
        let repo = data.join("repo");
        let worktree = data.join("card");
        let git = |cwd: &Path, args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(cwd)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        };
        git(&data, &["init", "-b", "main", repo.to_str().unwrap()]);
        git(
            &repo,
            &[
                "-c",
                "user.name=fiction",
                "-c",
                "user.email=fiction@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "fiction",
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "task/card",
                worktree.to_str().unwrap(),
            ],
        );
        std::fs::write(worktree.join("unfinished"), "preserve").unwrap();
        let sha = "2222222222222222222222222222222222222222";
        for expected in [None, Some(sha)] {
            for ci in [
                CiState::Red,
                CiState::Pending,
                CiState::Blocked("ci_new_failures：suite::new".into()),
            ] {
                let result = run_checked_target(
                    &data,
                    &worktree,
                    expected,
                    |_| Ok((sha.into(), ci.clone())),
                    |_, _, _| panic!("CI gate bypassed"),
                );
                assert_eq!(
                    result.unwrap_err(),
                    match &ci {
                        CiState::Red => "ci_red",
                        CiState::Pending => "ci_pending",
                        CiState::Blocked(reason) => reason,
                        CiState::Green => unreachable!(),
                    }
                );
            }
        }
        let mut calls = 0;
        for expected in [None, Some(sha)] {
            let result = run_checked_target(
                &data,
                &worktree,
                expected,
                |_| Ok((sha.into(), CiState::Green)),
                |_, cwd, _| {
                    assert_eq!(
                        std::fs::canonicalize(cwd).unwrap(),
                        std::fs::canonicalize(&repo).unwrap()
                    );
                    calls += 1;
                    Err("dirty".into())
                },
            );
            assert!(result.is_err());
        }
        assert_eq!(calls, 1);
        assert_eq!(
            std::fs::read_to_string(worktree.join("unfinished")).unwrap(),
            "preserve"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn freshness_activation_requires_runner_drain_receipt_and_idle_jobs() {
        let dir = scratch();
        write_json(
            &dir.join("update-activate.json"),
            &"2222222222222222222222222222222222222222",
        )
        .unwrap();
        let process = crate::client::device::RuntimeProcessInfo {
            role: "runner".into(),
            pid: std::process::id(),
            started_at: crate::device_state::process_start(std::process::id()).unwrap(),
            build_commit: "1111111".into(),
            official_runner: true,
            command: String::new(),
        };
        assert!(!runner_drained(&dir, &process).unwrap());
        write_drain_receipt(&dir).unwrap();
        assert!(runner_drained(&dir, &process).unwrap());
        let mut replaced = process.clone();
        replaced.started_at = "another process".into();
        assert!(!runner_drained(&dir, &replaced).unwrap());
        let processes = vec![process];
        assert!(activation_idle(&dir, &processes).unwrap());
        let now = crate::protocol::now_ms();
        crate::jobs::persist(&dir, "fiction-running", "a", "b", "inflight", "", "", now);
        assert!(!activation_idle(&dir, &processes).unwrap());
        crate::jobs::persist(&dir, "fiction-running", "a", "b", "done", "", "", now + 1);
        assert!(activation_idle(&dir, &processes).unwrap());
        assert!(!activation_idle(&dir, &[replaced]).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn freshness_uses_origin_not_gh_repo_override_and_rejects_short_activation_sha() {
        for origin in [
            "git@github.com:picoo-studio/rumi.git",
            "https://github.com/picoo-studio/rumi.git",
            "ssh://git@github.com/picoo-studio/rumi.git",
        ] {
            assert_eq!(github_origin(origin).unwrap(), "picoo-studio/rumi");
        }
        assert!(github_origin("https://github.com.example.invalid/owner/repo").is_err());
        let dir = scratch();
        assert!(request_activation(Path::new("/fiction/unused"), &dir, &dir, "2222222").is_err());
        assert!(!dir.join("update-activate.json").exists());
        assert!(request_activation(
            Path::new("/usr/bin/false"),
            &dir,
            &dir,
            "2222222222222222222222222222222222222222"
        )
        .is_err());
        assert!(!dir.join("update-activate.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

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
        assert!(run_checked_target(
            &dir,
            &dir,
            None,
            |_| panic!("protected hub must not query CI"),
            |_, _, _| panic!("protected hub must not update")
        )
        .unwrap_err()
        .contains("受保护"));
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
