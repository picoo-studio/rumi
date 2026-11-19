use std::path::{Path, PathBuf};
use std::process::Command;

use crate::protocol::{BinaryState, DeploymentState, ProcessState, RepositoryState};

#[derive(Debug)]
pub(crate) struct CiReport {
    pub failures: std::collections::BTreeSet<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CiBaseline {
    pub sha: String,
    pub failures: std::collections::BTreeSet<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CiGate {
    pub sha: String,
    pub state: crate::update::CiState,
    pub baseline: Option<CiBaseline>,
}

pub(crate) fn read_ci_gate(data: &Path) -> Result<CiGate, String> {
    match std::fs::read(data.join("ci-gate.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "CI 门禁记录无效".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(CiGate {
            sha: String::new(),
            state: crate::update::CiState::Pending,
            baseline: None,
        }),
        Err(error) => Err(format!("读取 CI 门禁失败：{error}")),
    }
}

pub(crate) fn record_ci(
    data: &Path,
    sha: &str,
    report: Result<CiReport, crate::update::CiState>,
) -> Result<crate::update::CiState, String> {
    use crate::update::CiState;
    let mut gate = read_ci_gate(data)?;
    gate.sha = sha.into();
    gate.state = match report {
        Err(state) => state,
        Ok(report) => {
            let added: Vec<_> = report
                .failures
                .iter()
                .filter(|name| {
                    gate.baseline
                        .as_ref()
                        .is_some_and(|baseline| !baseline.failures.contains(*name))
                })
                .cloned()
                .collect();
            if added.is_empty() {
                gate.baseline = Some(CiBaseline {
                    sha: sha.into(),
                    failures: report.failures,
                });
                CiState::Green
            } else {
                CiState::Blocked(format!("ci_new_failures：{}", added.join(", ")))
            }
        }
    };
    crate::update::write_json(&data.join("ci-gate.json"), &gate)?;
    Ok(gate.state)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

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
    let version = if mtime_ms.is_some() {
        read_value(
            errors,
            path.to_str()
                .ok_or("release 路径不是 UTF-8".into())
                .and_then(|exe| {
                    capture(path.parent().unwrap_or(Path::new(".")), exe, &["--version"])
                }),
        )
    } else {
        None
    };
    let sha = version.as_deref().and_then(|version| {
        read_value(
            errors,
            crate::client::device::extract_build_commit(version)
                .ok_or("release 版本缺少 sha".into()),
        )
    });
    BinaryState {
        path: path.display().to_string(),
        version,
        sha,
        mtime_ms,
    }
}

pub(crate) fn process_start(pid: u32) -> Result<String, String> {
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
                env!("RUMI_BUILD_COMMIT")
            ),
            sha: env!("RUMI_BUILD_COMMIT").into(),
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

pub(crate) fn processes(data: &Path) -> Result<Vec<ProcessState>, String> {
    let entries = match std::fs::read_dir(data.join("runtime")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("读取进程状态目录失败：{error}")),
    };
    let mut processes = Vec::new();
    for entry in entries {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("读取进程状态失败：{error}")),
        };
        let process: ProcessState =
            serde_json::from_slice(&bytes).map_err(|error| format!("进程状态无效：{error}"))?;
        // PID alone is not an identity: a stale record must not describe a replacement process.
        if process_start(process.pid).is_ok_and(|start| start == process.started_at) {
            processes.push(process);
        }
    }
    processes.sort_by_key(|process| (process.role.clone(), process.pid));
    Ok(processes)
}

pub(crate) fn collect(data: &Path, cwd: &Path) -> DeploymentState {
    collect_at(data, &crate::client::device::resolved_update_repo(cwd))
}

pub(crate) fn collect_at(data: &Path, repo: &Path) -> DeploymentState {
    let mut errors = Vec::new();
    let head = read_value(&mut errors, capture(repo, "git", &["rev-parse", "HEAD"]));
    let dirty = read_value(
        &mut errors,
        capture(repo, "git", &["status", "--porcelain"]),
    )
    .map(|text| !text.is_empty());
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
    let release = read_value(&mut errors, release_path(repo))
        .map(|path| binary_state(&path, &mut errors))
        .unwrap_or_default();
    let registered = read_value(&mut errors, processes(data)).unwrap_or_default();
    let processes = read_value(
        &mut errors,
        crate::client::device::collect_runtime_processes(data),
    )
    .unwrap_or_default()
    .into_iter()
    .map(|process| {
        registered
            .iter()
            .find(|row| row.pid == process.pid && row.started_at == process.started_at)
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

pub(crate) fn status_message(mut deployment: DeploymentState) -> crate::protocol::ClientMsg {
    let mut snapshot = crate::client::device::local_update_snapshot();
    if !deployment.repository.path.is_empty() {
        match crate::update::update_snapshot(Path::new(&deployment.repository.path)) {
            Ok(state) if !state.state.is_empty() => {
                snapshot.update_state = state.state;
                snapshot.update_error = state.error;
            }
            Ok(_) => {}
            Err(error) => {
                snapshot.update_state = "failed".into();
                snapshot.update_error = error.clone();
                deployment.errors.push(error);
            }
        }
    }
    crate::protocol::ClientMsg::DeviceStatus {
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
    net: tokio::sync::mpsc::Sender<crate::protocol::ClientMsg>,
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

    fn ci_report(failures: &[&str]) -> CiReport {
        CiReport {
            failures: failures.iter().map(|name| (*name).into()).collect(),
        }
    }

    #[test]
    fn freshness_gate_same_failures_pass_and_persist() {
        let data = crate::test_util::scratch();
        record_ci(&data, "old", Ok(ci_report(&["suite::old"]))).unwrap();
        assert_eq!(
            record_ci(&data, "next", Ok(ci_report(&["suite::old"]))).unwrap(),
            crate::update::CiState::Green
        );
        let gate = read_ci_gate(&data).unwrap();
        assert_eq!(gate.sha, "next");
        assert_eq!(
            gate.baseline.unwrap().failures,
            ci_report(&["suite::old"]).failures
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn freshness_gate_new_failure_blocks_and_names_it_without_advancing_baseline() {
        let data = crate::test_util::scratch();
        record_ci(&data, "old", Ok(ci_report(&["suite::old"]))).unwrap();
        assert_eq!(
            record_ci(&data, "next", Ok(ci_report(&["suite::new", "suite::old"]))).unwrap(),
            crate::update::CiState::Blocked("ci_new_failures：suite::new".into())
        );
        let gate = read_ci_gate(&data).unwrap();
        assert_eq!(gate.baseline.unwrap().sha, "old");
        assert_eq!(gate.sha, "next");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn freshness_gate_timeout_blocks_even_without_baseline() {
        let data = crate::test_util::scratch();
        let blocked = crate::update::CiState::Blocked("ci_test_incomplete：timed_out".into());
        assert_eq!(
            record_ci(&data, "next", Err(blocked.clone())).unwrap(),
            blocked
        );
        assert!(read_ci_gate(&data).unwrap().baseline.is_none());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn freshness_gate_no_baseline_seeds_and_passes_then_tracks_last_release() {
        let data = crate::test_util::scratch();
        assert_eq!(
            record_ci(&data, "first", Ok(ci_report(&["suite::old"]))).unwrap(),
            crate::update::CiState::Green
        );
        assert_eq!(read_ci_gate(&data).unwrap().baseline.unwrap().sha, "first");
        record_ci(&data, "fixed", Ok(ci_report(&[]))).unwrap();
        assert_eq!(
            record_ci(&data, "regression", Ok(ci_report(&["suite::old"]))).unwrap(),
            crate::update::CiState::Blocked("ci_new_failures：suite::old".into())
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        capture(repo, "git", args).unwrap()
    }

    #[test]
    fn deployment_registration_uses_live_identity_and_rejects_reused_pid() {
        let data = crate::test_util::scratch();
        let registration = Registration::new(&data, "runner").unwrap();
        let rows = processes(&data).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha, env!("RUMI_BUILD_COMMIT"));
        let mut stale = rows[0].clone();
        stale.started_at = "another-process-start".into();
        std::fs::write(&registration.0, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(processes(&data).unwrap().is_empty());
        std::fs::write(&registration.0, b"invalid").unwrap();
        assert!(processes(&data).unwrap_err().contains("进程状态无效"));
        drop(registration);
        assert!(processes(&data).unwrap().is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deployment_collects_repo_lag_dirty_custom_release_and_true_running_version() {
        use std::os::unix::fs::PermissionsExt;
        let repo = crate::test_util::scratch();
        let data = crate::test_util::scratch();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(repo.join("Cargo.toml"),
            "[package]\nname=\"rumi\"\nversion=\"0.0.0\"\nedition=\"2021\"\n[workspace]\n[[bin]]\nname=\"rumi\"\npath=\"main.rs\"\n").unwrap();
        std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "artifacts/\nCargo.lock\n").unwrap();
        std::fs::create_dir(repo.join(".cargo")).unwrap();
        std::fs::write(
            repo.join(".cargo/config.toml"),
            "[build]\ntarget-dir=\"artifacts\"\n",
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "initial"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("later"), "next").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "later"]);
        let origin = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &origin]);
        git(&repo, &["switch", "--detach", &head]);
        std::fs::write(repo.join("wip"), "dirty").unwrap();
        let release = repo.join("artifacts/release/rumi");
        std::fs::create_dir_all(release.parent().unwrap()).unwrap();
        std::fs::write(&release, "#!/bin/sh\nprintf 'rumi 0.1.1.abcdef1\\n'\n").unwrap();
        std::fs::set_permissions(&release, std::fs::Permissions::from_mode(0o755)).unwrap();
        let registration = Registration::new(&data, "runner").unwrap();
        let mut old = processes(&data).unwrap().remove(0);
        old.sha = "1234567".into();
        old.version = "rumi 0.1.1.1234567".into();
        std::fs::write(&registration.0, serde_json::to_vec(&old).unwrap()).unwrap();
        let state = collect_at(&data, &repo);
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert_eq!(state.repository.head, Some(head));
        assert_eq!(state.repository.origin_main, Some(origin));
        assert_eq!(state.repository.behind, Some(1));
        assert_eq!(state.repository.dirty, Some(true));
        assert_eq!(
            Path::new(&state.release.path).canonicalize().unwrap(),
            release.canonicalize().unwrap()
        );
        assert_eq!(state.release.sha.as_deref(), Some("abcdef1"));
        assert!(state.release.mtime_ms.unwrap() > 0);
        let running = state
            .processes
            .iter()
            .find(|row| row.pid == old.pid)
            .unwrap();
        assert_eq!(running.version, old.version);
        assert_eq!(
            running.sha, "1234567",
            "must not read the new executable as the running version"
        );
        assert_eq!(state.needs_restart(running), Some(true));
        assert!(state.summary().starts_with("落后 1 · 脏 · 待构建"));
        assert!(state.summary().contains("需重启 runner"));
        std::fs::remove_file(&release).unwrap();
        let missing = collect_at(&data, &repo);
        assert!(missing.release.sha.is_none());
        assert!(!missing.errors.is_empty());
        assert!(missing.summary().contains("状态未知"));
        drop(registration);
        std::fs::remove_dir_all(repo).unwrap();
        std::fs::remove_dir_all(data).unwrap();
    }
}
