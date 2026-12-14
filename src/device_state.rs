use std::process::Command;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use rumi_core::protocol::{now_ms, BinaryState, DeploymentState, ProcessState, RepositoryState};

fn capture(cwd: &Path, bin: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(bin)
        .args(args)
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("{bin} 启动失败：{error}"))?;
    if !output.status.success() {
        // Commands may include credentials in stderr; publish only the operation and exit status.
        return Err(format!(
            "{bin} {} 失败：{}",
            args.first().unwrap_or(&""),
            output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|_| format!("{bin} 输出不是 UTF-8"))
}

fn read_value<T>(errors: &mut Vec<String>, result: Result<T, String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(error);
            None
        }
    }
}

pub(crate) fn release_path(repo: &Path) -> Result<PathBuf, String> {
    let text = capture(
        repo,
        "cargo",
        &["metadata", "--no-deps", "--format-version", "1"],
    )?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("cargo metadata 无效：{error}"))?;
    let target = value["target_directory"]
        .as_str()
        .ok_or("缺少 Cargo target_directory")?;
    Ok(Path::new(target)
        .join("release")
        .join(format!("rumi{}", std::env::consts::EXE_SUFFIX)))
}

pub(crate) fn release_version(path: &Path) -> Result<String, String> {
    let exe = path.to_str().ok_or("release 路径不是 UTF-8")?;
    capture(path.parent().unwrap_or(Path::new(".")), exe, &["--version"])
}

pub(crate) fn release_commit(version: &str) -> Result<&str, String> {
    for token in version.split_whitespace() {
        let candidate = token.rsplit_once('.').map_or(token, |(_, tail)| tail);
        if candidate.len() >= 7 && candidate.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(&candidate[..candidate.len().min(12)]);
        }
    }
    Err("release 版本缺少 sha".into())
}

fn binary_state(path: &Path, errors: &mut Vec<String>) -> BinaryState {
    let mtime_ms = read_value(
        errors,
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .map_err(|error| format!("release mtime 读取失败：{error}"))
            .and_then(|time| {
                time.duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as u64)
                    .map_err(|error| error.to_string())
            }),
    );
    let version = mtime_ms.and_then(|_| read_value(errors, release_version(path)));
    let sha = version
        .as_deref()
        .and_then(|version| read_value(errors, release_commit(version)))
        .map(str::to_owned);
    BinaryState {
        path: path.display().to_string(),
        version,
        sha,
        mtime_ms,
    }
}

pub(crate) fn process_start(pid: u32) -> Result<String, String> {
    static SELF_START: std::sync::OnceLock<(u32, String)> = std::sync::OnceLock::new();
    let is_self = pid == std::process::id();
    // Only our own PID cannot be recycled while we are using this cache.
    if is_self {
        if let Some((_, start)) = SELF_START.get().filter(|(cached, _)| *cached == pid) {
            return Ok(start.clone());
        }
    }
    let start = query_process_start(pid)?;
    if is_self {
        let _ = SELF_START.set((pid, start.clone()));
    }
    Ok(start)
}

fn query_process_start(pid: u32) -> Result<String, String> {
    capture(
        Path::new("."),
        "ps",
        &["-p", &pid.to_string(), "-o", "lstart="],
    )
    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
    .and_then(|text| {
        if text.is_empty() {
            Err("进程已退出".into())
        } else {
            Ok(text)
        }
    })
}

pub(crate) fn process_starts() -> Result<HashMap<u32, String>, String> {
    let text = capture(Path::new("."), "ps", &["-axo", "pid=,lstart="])?;
    let mut starts = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let pid = parts
            .next()
            .and_then(|pid| pid.parse::<u32>().ok())
            .ok_or("ps 输出缺少进程 PID")?;
        starts.insert(pid, parts.collect::<Vec<_>>().join(" "));
    }
    if starts.is_empty() {
        return Err("ps 未返回进程列表".into());
    }
    Ok(starts)
}

pub(crate) struct Registration(PathBuf);

impl Registration {
    pub(crate) fn new(data: &Path, role: &str) -> Result<Self, String> {
        let pid = std::process::id();
        let process = ProcessState {
            role: role.into(),
            pid,
            version: format!(
                "rumi {}.{}",
                env!("CARGO_PKG_VERSION"),
                crate::build_commit()
            ),
            sha: crate::build_commit().into(),
            started_at: process_start(pid)?,
            started_at_ms: now_ms(),
        };
        let dir = data.join("runtime");
        std::fs::create_dir_all(&dir).map_err(|error| format!("创建运行状态目录失败：{error}"))?;
        let path = dir.join(format!("{pid}.json"));
        let bytes = serde_json::to_vec(&process).map_err(|error| error.to_string())?;
        let pending = path.with_extension("pending");
        std::fs::write(&pending, &bytes)
            .and_then(|_| std::fs::rename(&pending, &path))
            .map_err(|error| format!("写进程状态失败：{error}"))?;
        Ok(Self(path))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::log_err_here(&format!("清理进程状态失败：{error}"));
            }
        }
    }
}

fn read_registration(path: &Path, pid: u32) -> Result<Option<ProcessState>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取进程状态失败：{error}")),
    };
    let process: ProcessState = match serde_json::from_slice(&bytes) {
        Ok(process) => process,
        Err(error) => {
            crate::log_err_here(&format!(
                "忽略坏进程状态 {}：{error}",
                crate::short_path(path)
            ));
            return Ok(None);
        }
    };
    if process.pid != pid {
        crate::log_err_here(&format!(
            "忽略进程状态 {}：pid 不匹配（文件名 {}，内容 {}）",
            crate::short_path(path),
            pid,
            process.pid
        ));
        return Ok(None);
    }
    Ok(Some(process))
}

pub(crate) fn is_registered_hub(data: &Path) -> Result<bool, String> {
    let pid = std::process::id();
    let record = read_registration(&data.join("runtime").join(format!("{pid}.json")), pid)?;
    Ok(record.is_some_and(|record| {
        record.role == "hub" && process_start(pid).is_ok_and(|start| start == record.started_at)
    }))
}

pub(crate) fn registrations(data: &Path) -> Result<HashMap<u32, ProcessState>, String> {
    let entries = match std::fs::read_dir(data.join("runtime")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(format!("读取进程状态目录失败：{error}")),
    };
    let mut processes = HashMap::new();
    for entry in entries {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(pid_from_name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(process) = read_registration(&path, pid_from_name)? {
            processes.insert(pid_from_name, process);
        }
    }
    Ok(processes)
}

pub(crate) fn source_head_sha(repo: &Path) -> Result<String, String> {
    let sha = capture(repo, "git", &["rev-parse", "--verify", "HEAD"])
        .map_err(|error| format!("读取源码提交失败：{error}"))?;
    if sha.is_empty() {
        return Err("读取源码提交失败：HEAD 为空".into());
    }
    Ok(sha)
}

pub(crate) fn collect(data: &Path, cwd: &Path) -> DeploymentState {
    collect_at(data, &crate::client::device::resolved_update_repo(cwd))
}

pub(crate) struct WorktreeStatus {
    pub(crate) branch: String,
    pub(crate) head: Option<String>,
    pub(crate) dirty: bool,
}

pub(crate) fn worktree_status(repo: &Path) -> Result<WorktreeStatus, String> {
    let status = capture(
        repo,
        "git",
        &["status", "--porcelain=v2", "--branch", "--no-ahead-behind"],
    )?;
    let branch = status
        .lines()
        .find_map(|line| line.strip_prefix("# branch.head "))
        .ok_or("git status 缺少分支")?;
    let head = status
        .lines()
        .find_map(|line| line.strip_prefix("# branch.oid "))
        .filter(|head| !head.is_empty() && *head != "(initial)");
    Ok(WorktreeStatus {
        branch: branch.into(),
        head: head.map(str::to_owned),
        dirty: status.lines().any(|line| !line.starts_with("# ")),
    })
}

fn repository_head_and_dirty(
    repo: &Path,
    errors: &mut Vec<String>,
) -> (Option<String>, Option<bool>) {
    if let Ok(status) = worktree_status(repo) {
        if status.head.is_some() {
            return (status.head, Some(status.dirty));
        }
    }
    // Keep reporting the two fields independently for unborn or unreadable worktrees.
    let head = read_value(errors, source_head_sha(repo));
    let dirty = read_value(errors, capture(repo, "git", &["status", "--porcelain"]))
        .map(|text| !text.is_empty());
    (head, dirty)
}

pub(crate) fn collect_at(data: &Path, repo: &Path) -> DeploymentState {
    collect_with_release(data, repo, || release_path(repo))
}

pub(crate) fn collect_with_release(
    data: &Path,
    repo: &Path,
    release_path: impl FnOnce() -> Result<PathBuf, String>,
) -> DeploymentState {
    let mut errors = Vec::new();
    let (head, dirty) = repository_head_and_dirty(repo, &mut errors);
    let origin_main = read_value(
        &mut errors,
        capture(
            repo,
            "git",
            &["rev-parse", "--verify", "refs/remotes/origin/main"],
        ),
    );
    let behind = read_value(
        &mut errors,
        capture(
            repo,
            "git",
            &["rev-list", "--count", "HEAD..refs/remotes/origin/main"],
        )
        .and_then(|text| text.parse::<u64>().map_err(|_| "落后计数无效".into())),
    );
    let release = read_value(&mut errors, release_path())
        .map(|path| binary_state(&path, &mut errors))
        .unwrap_or_default();
    let registered = read_value(&mut errors, registrations(data));
    let processes = read_value(
        &mut errors,
        registered
            .as_ref()
            .map(|rows| crate::client::device::scan_runtime_processes(data, rows))
            .transpose(),
    )
    .flatten()
    .unwrap_or_default()
    .into_iter()
    .map(|process| {
        registered
            .as_ref()
            .and_then(|rows| rows.get(&process.pid))
            .filter(|row| row.started_at == process.started_at)
            .cloned()
            .unwrap_or(ProcessState {
                role: process.role,
                pid: process.pid,
                sha: process.build_commit,
                started_at: process.started_at,
                ..Default::default()
            })
    })
    .collect();
    DeploymentState {
        observed_at_ms: now_ms(),
        repository: RepositoryState {
            path: repo.display().to_string(),
            head,
            dirty,
            origin_main,
            behind,
        },
        release,
        processes,
        errors,
    }
}

pub(crate) async fn collect_async(data: PathBuf, cwd: PathBuf) -> Result<DeploymentState, String> {
    tokio::task::spawn_blocking(move || collect(&data, &cwd))
        .await
        .map_err(|error| format!("设备状态采集退出：{error}"))
}

pub(crate) fn status_message(deployment: DeploymentState) -> rumi_core::protocol::ClientMsg {
    let snapshot = crate::client::device::local_update_snapshot();
    rumi_core::protocol::ClientMsg::DeviceStatus {
        sha: snapshot.sha,
        update_state: snapshot.update_state,
        update_error: snapshot.update_error,
        deployment: Some(deployment),
    }
}

pub(crate) struct Reporter(tokio::task::JoinHandle<()>);

impl Drop for Reporter {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn report(
    data: PathBuf,
    cwd: PathBuf,
    net: tokio::sync::mpsc::Sender<rumi_core::protocol::ClientMsg>,
) -> Reporter {
    Reporter(tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        tick.tick().await;
        loop {
            tokio::select! {
                _ = net.closed() => break,
                _ = tick.tick() => {}
            }
            match collect_async(data.clone(), cwd.clone()).await {
                Ok(state) => {
                    if net.send(status_message(state)).await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    crate::log_err(&data, &error);
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_commit_accepts_version_suffix_and_legacy_standalone_sha() {
        assert_eq!(
            release_commit("rumi 0.1.0+20261214.Abc1234").unwrap(),
            "Abc1234"
        );
        assert_eq!(
            release_commit("rumi 0.1.0 0123456789abcdef").unwrap(),
            "0123456789ab"
        );
        assert_eq!(
            release_commit("rumi 0.1.0.123456 (abcdef0)").unwrap_err(),
            "release 版本缺少 sha"
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rumi-device-state-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn repository_status_reports_head_and_dirtiness_independently() {
        let repo = temp_dir("repo-status");
        capture(&repo, "git", &["init", "-q"]).unwrap();
        let mut errors = Vec::new();
        let head_error = source_head_sha(&repo).unwrap_err();
        assert_eq!(
            repository_head_and_dirty(&repo, &mut errors),
            (None, Some(false))
        );
        assert_eq!(errors, [head_error]);

        capture(
            &repo,
            "git",
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
        )
        .unwrap();
        let sha = capture(&repo, "git", &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(source_head_sha(&repo).unwrap(), sha);
        errors.clear();
        assert_eq!(
            repository_head_and_dirty(&repo, &mut errors),
            (Some(sha.clone()), Some(false))
        );
        std::fs::write(repo.join("untracked"), "").unwrap();
        assert_eq!(
            repository_head_and_dirty(&repo, &mut errors),
            (Some(sha), Some(true))
        );
        assert!(errors.is_empty());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn processes_ignore_non_pid_json() {
        let data = temp_dir("ignore-non-pid");
        let runtime = data.join("runtime");
        std::fs::create_dir_all(&runtime).expect("创建 runtime");
        std::fs::write(runtime.join("remote-export.json"), "[[1,2],[3,4]]").expect("写坏文件");
        let rows = registrations(&data).expect("读取进程状态");
        assert!(rows.is_empty(), "非 pid 文件应被忽略");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn processes_keep_valid_pid_record() {
        let data = temp_dir("valid-pid");
        let runtime = data.join("runtime");
        std::fs::create_dir_all(&runtime).expect("创建 runtime");

        let pid = std::process::id();
        let started_at = process_start(pid).expect("读取当前进程启动时间");
        let process = ProcessState {
            role: "tui".into(),
            pid,
            version: "rumi test".into(),
            sha: "deadbee".into(),
            started_at,
            started_at_ms: 1,
        };
        let bytes = serde_json::to_vec(&process).expect("序列化进程");
        std::fs::write(runtime.join(format!("{pid}.json")), bytes).expect("写进程状态");

        let rows = registrations(&data).expect("读取进程状态");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[&pid], process);
        let active = crate::client::device::scan_runtime_processes(&data, &rows).unwrap();
        assert!(active
            .iter()
            .any(|row| row.pid == pid && row.build_commit == process.sha));

        let mut stale = rows;
        stale.get_mut(&pid).unwrap().started_at = "old process".into();
        let active = crate::client::device::scan_runtime_processes(&data, &stale).unwrap();
        assert!(!active
            .iter()
            .any(|row| row.pid == pid && row.build_commit == process.sha));
        let _ = std::fs::remove_dir_all(&data);
    }
}
