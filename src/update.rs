//! Shared CLI/TUI update and reload helpers.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::process_util::is_executable_file;

const RUMI_BIN_NAME: &str = "rumi";
const PROTECTED_HUB_PORT: u16 = 18787;

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    &sha[..end]
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UpdateOptions {
    pub restart: bool,
    pub progress: bool,
}

struct UpdateProgress {
    started: Option<Instant>,
    stages: u8,
}

impl UpdateProgress {
    fn new(options: UpdateOptions) -> Self {
        Self {
            started: options.progress.then(Instant::now),
            stages: if options.restart { 4 } else { 3 },
        }
    }

    fn stage(&self, stage: u8, message: &str) {
        if let Some(started) = self.started {
            eprintln!(
                "[{stage}/{}] {message}（累计 {:.1} 秒）",
                self.stages,
                started.elapsed().as_secs_f64()
            );
        }
    }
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
        &crate::client::device::update_repo_candidate(&cwd),
        None,
        options,
    )
}

pub(crate) fn run_target_with_options(
    data: &Path,
    cwd: &Path,
    expected: Option<&str>,
    options: UpdateOptions,
) -> Result<String, String> {
    let progress = UpdateProgress::new(options);
    run_checked_target(
        data,
        cwd,
        expected,
        |repo| crate::device_state::source_head_sha(repo),
        |data, repo, head, options| build_and_install(data, repo, &head, options, &progress),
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
    if protected_deployment(data) {
        return Err("18787 本地 hub 受保护，已跳过".into());
    }
    let (repo, common_dir) = crate::client::device::primary_repo_and_common_dir(cwd)?;
    cleanup_legacy_update_state(data, &repo, common_dir);
    let sha = sha_query(&repo)?;
    if expected.is_some_and(|expected| expected != sha) {
        return Err("主线已变化".into());
    }
    action(data, &repo, &sha, options)
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("git 执行失败：{error}"))
}

fn origin_main_sha(cwd: &Path) -> Result<String, String> {
    let output = git_output(cwd, &["fetch", "origin", "main"])?;
    if !output.status.success() {
        return Err(format!("git fetch 失败：{}", output.status));
    }
    let output = git_output(cwd, &["rev-parse", "refs/remotes/origin/main"])?;
    if !output.status.success() {
        return Err(format!("读取 origin/main 失败：{}", output.status));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err("FETCH_HEAD 为空".into());
    }
    Ok(sha)
}

fn checkout_fetched_main(cwd: &Path, target_sha: &str) -> Result<(), String> {
    if !matches!(target_sha.len(), 40 | 64) || !target_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("无效的目标提交 SHA".into());
    }
    let status = crate::device_state::worktree_status(cwd)?;
    if status.branch != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }

    if status.dirty {
        return Err("工作区不干净，跳过更新".into());
    }

    if status.head.ok_or("读取源码提交失败：HEAD 为空")? != target_sha {
        let merge = git_output(cwd, &["merge", "--ff-only", target_sha])?;
        if !merge.status.success() {
            return Err(format!("git merge --ff-only 失败：{}", merge.status));
        }

        let source_after = crate::device_state::source_head_sha(cwd)?;
        if source_after != target_sha {
            let short: String = source_after.chars().take(12).collect();
            return Err(format!(
                "更新后源码提交不匹配：期望 {target_sha}，实际 {short}"
            ));
        }
    }
    Ok(())
}

fn cleanup_legacy_update_state(data: &Path, repo: &Path, common_dir: Option<PathBuf>) {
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
    let storage = common_dir.map_or_else(|| crate::repo_policy::absolute_common_dir(repo), Ok);
    if let Ok(storage) = storage {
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
    } else if let Err(error) = storage {
        crate::log_err_here(&format!("无法定位旧更新状态：{error}"));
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
    match hub_action(data, &meta, binary)? {
        HubAction::Skip => Ok("无需（受保护或 18787，已跳过）".into()),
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
    head: &str,
    options: UpdateOptions,
    progress: &UpdateProgress,
) -> Result<String, String> {
    // 先做分支/脏检查，脏工作区立即拒绝，不浪费编译。
    let status = crate::device_state::worktree_status(repo)?;
    if status.branch != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }
    if status.dirty {
        return Err("工作区不干净，跳过更新".into());
    }
    // cargo 只增不删：编译前先清过期产物，避免 deps/incremental 无限膨胀拖慢构建。
    let freed = crate::repo_policy::prune_build_caches(repo);
    if options.progress && freed > 0 {
        eprintln!(
            "已清理过期编译产物 {:.1} GiB",
            freed as f64 / (1024.0 * 1024.0 * 1024.0)
        );
    }
    // fetch 走网络（约数秒），与当前 HEAD 的预编译并行，把网络等待藏进编译里；
    // 预编译同时预热增量缓存，快进后只需增量重编改动部分。
    progress.stage(1, "拉取主线（与预编译并行）");
    let fetch_repo = repo.to_path_buf();
    let fetch = std::thread::spawn(move || origin_main_sha(&fetch_repo));
    let prebuilt = build_release(repo, options.progress);
    let sha = fetch
        .join()
        .map_err(|_| "git fetch 线程异常退出".to_string())??;
    checkout_fetched_main(repo, &sha)?;
    let head_after = crate::device_state::source_head_sha(repo)?;
    let sha = sha.as_str();
    progress.stage(2, "编译 release");
    let binary = if head_after != head {
        build_release(repo, options.progress)?
    } else {
        prebuilt?
    };
    progress.stage(3, "校验并安装");
    let (binary, deployment) = if options.restart {
        let deployment =
            crate::device_state::collect_with_release(data, repo, || Ok(binary.clone()));
        if !deployment.errors.is_empty() {
            return Err(format!(
                "更新状态采集不完整：{}",
                deployment.errors.join("；")
            ));
        }
        validate_install_commit(
            sha,
            deployment
                .repository
                .head
                .as_deref()
                .ok_or("缺少源码 HEAD")?,
            deployment
                .release
                .sha
                .as_deref()
                .ok_or("缺少 release sha")?,
        )?;
        (binary, Some(deployment))
    } else {
        let version = crate::device_state::release_version(&binary)?;
        let release_sha = crate::device_state::release_commit(&version)?;
        let head = crate::device_state::source_head_sha(repo)?;
        validate_install_commit(sha, &head, release_sha)?;
        (binary, None)
    };
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = resolve_install_target(
        &current,
        std::env::var_os("PATH").as_deref(),
        std::ffi::OsStr::new(RUMI_BIN_NAME),
        &binary,
    )?;
    let installed = install_binary(&binary, &target)?;
    let version = short_sha(sha);
    let status = if installed {
        format!("已安装新版本（{version}）")
    } else {
        format!("已是当前版本（{version}），无需安装")
    };
    if let Some(deployment) = deployment {
        progress.stage(4, "检查并重启");
        let processes = crate::client::device::collect_runtime_processes(data)?;
        let restarted = crate::cli::restart_outdated_runners(&processes, &binary, &deployment)?;
        let hub = restart_outdated_hub(data, &binary)?;
        Ok(format!(
            "{status}，runner 重启 {} 个，hub={hub}",
            restarted.len()
        ))
    } else if installed {
        Ok(format!("{status}，重启后生效"))
    } else {
        Ok(status)
    }
}

fn build_release(cwd: &Path, show_progress: bool) -> Result<PathBuf, String> {
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "build",
            "--release",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(cwd);
    if show_progress {
        cargo.stderr(Stdio::inherit());
    }
    let build = cargo.output().map_err(|e| format!("cargo 执行失败：{e}"))?;
    if !build.status.success() {
        return Err(format!("cargo build --release 失败：{}", build.status));
    }
    built_release_path(&build.stdout)
}

fn built_release_path(output: &[u8]) -> Result<PathBuf, String> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "reason", rename_all = "kebab-case")]
    enum Message {
        CompilerArtifact {
            target: Target,
            executable: Option<PathBuf>,
        },
        #[serde(other)]
        Other,
    }

    #[derive(serde::Deserialize)]
    struct Target {
        name: String,
        kind: Vec<String>,
    }

    let mut path = None;
    for line in output
        .split(|&byte| byte == b'\n')
        .filter(|line| line.starts_with(b"{"))
    {
        let msg = serde_json::from_slice::<Message>(line)
            .map_err(|error| format!("读取 Cargo 构建结果失败：{error}"))?;
        if let Message::CompilerArtifact {
            target,
            executable: Some(exe),
        } = msg
        {
            if target.name == RUMI_BIN_NAME && target.kind.iter().any(|kind| kind == "bin") {
                if path.as_ref().is_some_and(|previous| previous != &exe) {
                    return Err("Cargo 返回多个 Rumi 可执行产物".into());
                }
                path = Some(exe);
            }
        }
    }
    path.ok_or_else(|| "Cargo 未返回 Rumi 可执行产物".into())
}

fn validate_install_commit(expected: &str, head: &str, release_sha: &str) -> Result<(), String> {
    if head != expected {
        return Err("构建期间源码 HEAD 已变化，未安装或重启".into());
    }
    if !rumi_core::protocol::sha_prefix_matches(release_sha, head) {
        return Err("release 与源码 HEAD 不一致，未安装或重启".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn update_fast_forwards_only_to_the_fetched_commit() {
        use super::{checkout_fetched_main, git_output, origin_main_sha};
        use crate::device_state::source_head_sha;
        use std::fs;

        let dir =
            std::env::temp_dir().join(format!("rumi-pinned-update-{}", rumi_core::protocol::nid()));
        let repo = dir.join("checkout");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = git_output(&repo, args).unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Update Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let base = source_head_sha(&repo).unwrap();
        git(&["switch", "-c", "remote-history"]);
        git(&["commit", "--allow-empty", "-m", "fetched"]);
        let fetched = source_head_sha(&repo).unwrap();
        git(&["init", "--bare", "../origin.git"]);
        git(&["remote", "add", "origin", "../origin.git"]);
        git(&["push", "origin", "HEAD:refs/heads/main"]);
        let target = origin_main_sha(&repo).unwrap();
        assert_eq!(target, fetched);
        git(&["commit", "--allow-empty", "-m", "newer"]);
        git(&["push", "origin", "HEAD:refs/heads/main"]);
        assert_eq!(
            checkout_fetched_main(&repo, &target).unwrap_err(),
            "主仓目录不在 main，跳过更新"
        );
        git(&["switch", "--detach", "main"]);
        assert_eq!(
            checkout_fetched_main(&repo, &target).unwrap_err(),
            "主仓目录不在 main，跳过更新"
        );
        git(&["switch", "main"]);

        fs::write(repo.join("untracked"), "local change").unwrap();
        assert_eq!(
            checkout_fetched_main(&repo, &target).unwrap_err(),
            "工作区不干净，跳过更新"
        );
        git(&["add", "untracked"]);
        assert_eq!(
            checkout_fetched_main(&repo, &target).unwrap_err(),
            "工作区不干净，跳过更新"
        );
        assert_eq!(source_head_sha(&repo).unwrap(), base);
        git(&["rm", "-f", "untracked"]);

        checkout_fetched_main(&repo, &target).unwrap();
        assert_eq!(source_head_sha(&repo).unwrap(), target);
        checkout_fetched_main(&repo, &target).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn release_path_comes_from_the_rumi_executable_artifact() {
        let output = br#"
{"reason":"compiler-artifact","target":{"name":"helper","kind":["bin"]},"executable":"/target/release/helper"}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["bin"]},"executable":"/custom/target-triple/release/rumi","fresh":true}
{"reason":"build-finished","success":true}
"#;
        assert_eq!(
            super::built_release_path(output).unwrap(),
            std::path::PathBuf::from("/custom/target-triple/release/rumi")
        );
        assert!(
            super::built_release_path(br#"{"reason":"build-finished","success":true}"#).is_err()
        );

        let mut ambiguous = output.to_vec();
        ambiguous.extend_from_slice(
            br#"{"reason":"compiler-artifact","target":{"name":"rumi","kind":["bin"]},"executable":"/other/rumi"}"#,
        );
        assert_eq!(
            super::built_release_path(&ambiguous).unwrap_err(),
            "Cargo 返回多个 Rumi 可执行产物"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_uses_the_exact_separate_git_metadata_path() {
        use std::fs;
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "rumi-update-git-dir-{}",
            rumi_core::protocol::nid()
        ));
        fs::create_dir(&dir).unwrap();
        let data = dir.join("data");
        fs::create_dir(&data).unwrap();
        let repo = dir.join("checkout");
        let metadata = dir.join("admin ");
        assert!(Command::new("git")
            .args(["init", "-q", "--separate-git-dir"])
            .arg(&metadata)
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        let stale = metadata.join("rumi-update.json");
        let sibling = dir.join("admin");
        fs::create_dir(&sibling).unwrap();
        let untouched = sibling.join("rumi-update.json");
        fs::write(&stale, "old").unwrap();
        fs::write(&untouched, "unrelated").unwrap();

        super::cleanup_legacy_update_state(&data, &repo, None);

        assert!(!stale.exists());
        assert_eq!(fs::read_to_string(untouched).unwrap(), "unrelated");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn protected_deployment_rejects_update_and_worker_before_side_effects() {
        use std::fs;
        use std::path::Path;

        let data =
            std::env::temp_dir().join(format!("rumi-protection-{}", rumi_core::protocol::nid()));
        fs::create_dir(&data).unwrap();
        let stale = data.join("activation.lock");
        fs::write(&stale, "unchanged").unwrap();
        assert!(!super::protected_deployment(&data));
        assert!(super::protected_hub(&data, Some(18787)));

        let meta = serde_json::json!({
            "pid": 1, "exe": "fixture", "build": "fixture",
            "launch": {"host": "127.0.0.1", "port": 18787, "http_port": 0}
        });
        fs::write(data.join("hub.json"), meta.to_string()).unwrap();
        let result = super::run_checked_target(
            &data,
            Path::new("unused"),
            None,
            |_| panic!("must not fetch the update target"),
            |_, _, _, _| panic!("must not install an update"),
            super::UpdateOptions::default(),
        );
        assert_eq!(result.unwrap_err(), "18787 本地 hub 受保护，已跳过");
        super::worker(&[
            data.to_string_lossy().into_owned(),
            "invalid pid".into(),
            "".into(),
            "".into(),
        ])
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(stale).unwrap(), "unchanged");
        assert!(!data.join("reload.lock").exists());
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn installation_requires_both_source_and_binary_to_match_the_fetched_commit() {
        let fetched = "1234567890abcdef1234567890abcdef12345678";
        let moved = "1234567890abcdef1234567890abcdef12345679";
        assert!(super::validate_install_commit(fetched, fetched, "1234567").is_ok());
        assert!(super::validate_install_commit(fetched, moved, "1234567").is_err());
        assert!(super::validate_install_commit(fetched, fetched, "fedcba0").is_err());
        assert!(super::validate_install_commit(fetched, fetched, " \t").is_err());
    }

    #[test]
    fn installation_skips_identical_bytes_but_replaces_same_size_differences() {
        use std::fs;
        use std::time::SystemTime;

        let dir = std::env::temp_dir().join(format!("rumi-install-{}", rumi_core::protocol::nid()));
        fs::create_dir(&dir).unwrap();
        let source = dir.join("source");
        let target = dir.join("target");
        let mut bytes = vec![0; 70_001];
        fs::write(&source, &bytes).unwrap();
        fs::write(&target, &bytes).unwrap();
        let before = fs::metadata(&target).unwrap().modified().unwrap();
        fs::File::open(&source)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(!super::install_binary(&source, &target).unwrap());
        assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), before);

        *bytes.last_mut().unwrap() = 1;
        fs::write(&source, &bytes).unwrap();
        assert!(super::install_binary(&source, &target).unwrap());
        assert_eq!(fs::read(&target).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }
}

pub(crate) fn reload(
    data: &Path,
    host: &str,
    port: u16,
    token: &str,
    running_build: std::time::SystemTime,
) -> Result<(String, bool), String> {
    let _ = running_build;
    if !crate::cli::is_loopback(host) {
        return Err("/reload 只支持本机 hub".into());
    }
    if reload_hub_force_now(port, token, data)? {
        Ok(("hub=已重启 TUI=延后（空闲后重载）".into(), true))
    } else {
        Ok(("hub=重启请求已提交 TUI=延后（空闲后重载）".into(), true))
    }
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

fn protected_deployment(data: &Path) -> bool {
    protected_hub(data, None)
        || crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .is_some_and(|launch| launch.port == PROTECTED_HUB_PORT)
}

pub(crate) fn protected_hub(data: &Path, port: Option<u16>) -> bool {
    port == Some(PROTECTED_HUB_PORT)
        || crate::client::device::load_preferred_hub(data)
            .ok()
            .is_some_and(|hub| hub.port == Some(PROTECTED_HUB_PORT))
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
    if protected_hub(data, Some(launch.port)) {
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

pub(crate) async fn worker(args: &[String]) -> Result<(), String> {
    if args.len() != 4 {
        return Err("无效重载参数".into());
    }
    let data = Path::new(&args[0]);
    if protected_deployment(data) {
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

fn same_binary(source: &mut std::fs::File, target: &Path, mut len: u64) -> io::Result<bool> {
    let mut target = match std::fs::File::open(target) {
        Ok(file) => file,
        // An execute-only installation can still be replaced atomically.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut source_chunk = [0; 32 * 1024];
    let mut target_chunk = [0; 32 * 1024];
    while len > 0 {
        let count = len.min(source_chunk.len() as u64) as usize;
        source.read_exact(&mut source_chunk[..count])?;
        target.read_exact(&mut target_chunk[..count])?;
        if source_chunk[..count] != target_chunk[..count] {
            return Ok(false);
        }
        len -= count as u64;
    }
    Ok(source.read(&mut source_chunk[..1])? == 0 && target.read(&mut target_chunk[..1])? == 0)
}

fn install_binary(source: &Path, target: &Path) -> Result<bool, String> {
    use std::io::Seek;

    let source = std::fs::canonicalize(source).map_err(|e| format!("解析编译产物失败: {e}"))?;
    let target = std::fs::canonicalize(target).map_err(|e| format!("解析安装目标失败: {e}"))?;
    if source == target {
        return Ok(false);
    }
    let target_meta =
        std::fs::metadata(&target).map_err(|e| format!("读取安装目标权限失败: {e}"))?;
    let mut input = std::fs::File::open(&source).map_err(|e| format!("读取编译产物失败: {e}"))?;
    let source_meta = input
        .metadata()
        .map_err(|e| format!("读取编译产物元数据失败: {e}"))?;
    if source_meta.len() == target_meta.len() {
        if same_binary(&mut input, &target, source_meta.len())
            .map_err(|e| format!("比较安装产物失败: {e}"))?
        {
            return Ok(false);
        }
        input
            .rewind()
            .map_err(|e| format!("回到编译产物开头失败: {e}"))?;
    }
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
                std::fs::FileTimes::new()
                    .set_modified(source_meta.modified().map_err(|e| e.to_string())?),
            )
            .map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
        .map(|()| true)
        .map_err(|e| format!("原子替换 {} 失败: {e}", target.display()))
}
