//! Shared CLI/TUI self-update helpers (ported from `main`'s `src/update.rs`).

use std::ffi::OsStr;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const RUMI_BIN_NAME: &str = "rumi";

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    &sha[..end]
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UpdateOptions {
    pub progress: bool,
}

struct UpdateProgress {
    started: Option<Instant>,
}

impl UpdateProgress {
    fn new(options: UpdateOptions) -> Self {
        Self {
            started: options.progress.then(Instant::now),
        }
    }

    fn stage(&self, stage: u8, message: &str) {
        if let Some(started) = self.started {
            eprintln!(
                "[{stage}/3] {message}（累计 {:.1} 秒）",
                started.elapsed().as_secs_f64()
            );
        }
    }
}

pub(crate) fn run(options: UpdateOptions) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    run_at(&cwd, options)
}

pub(crate) fn run_at(cwd: &Path, options: UpdateOptions) -> Result<String, String> {
    let progress = UpdateProgress::new(options);
    let repo = primary_repo_root(cwd)?;
    let head = source_head_sha(&repo)?;
    build_and_install(&repo, &head, options, &progress)
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("git 执行失败：{error}"))
}

fn git_stdout(cwd: &Path, args: &[&str], err_label: &str) -> Result<String, String> {
    let output = git_output(cwd, args)?;
    if !output.status.success() {
        return Err(format!("{err_label}：{}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn exe_repo_candidate(exe: &Path) -> Option<PathBuf> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    for dir in exe.ancestors().skip(1) {
        if dir.file_name() == Some(OsStr::new("target")) {
            let repo = dir.parent()?;
            if repo.join("Cargo.toml").is_file() || repo.join(".git").exists() {
                return Some(repo.to_path_buf());
            }
        }
    }
    None
}

fn primary_repo_root(cwd: &Path) -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(candidate) = exe_repo_candidate(&exe) {
            if let Ok(root) = primary_repo_root_at(&candidate) {
                return Ok(root);
            }
        }
    }
    primary_repo_root_at(cwd)
}

fn primary_repo_root_at(cwd: &Path) -> Result<PathBuf, String> {
    let common_raw = git_stdout(
        cwd,
        &["rev-parse", "--git-common-dir"],
        "定位主仓 git 目录失败",
    )?;
    let common = {
        let p = PathBuf::from(&common_raw);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    let common = std::fs::canonicalize(&common)
        .map_err(|e| format!("解析 git 目录失败（{}）：{e}", common.display()))?;
    if common.file_name() == Some(OsStr::new(".git")) {
        if let Some(parent) = common.parent() {
            return Ok(parent.to_path_buf());
        }
    }
    let top = git_stdout(cwd, &["rev-parse", "--show-toplevel"], "定位仓库根目录失败")?;
    Ok(PathBuf::from(top))
}

fn source_head_sha(repo: &Path) -> Result<String, String> {
    let sha = git_stdout(repo, &["rev-parse", "HEAD"], "读取源码提交失败")?;
    if sha.is_empty() {
        return Err("HEAD 为空".into());
    }
    Ok(sha)
}

struct WorktreeStatus {
    branch: String,
    dirty: bool,
    head: Option<String>,
}

fn worktree_status(repo: &Path) -> Result<WorktreeStatus, String> {
    let branch = git_output(repo, &["symbolic-ref", "--short", "-q", "HEAD"])
        .map(|o| {
            if o.status.success() {
                String::from_utf8_lossy(&o.stdout).trim().to_string()
            } else {
                String::new()
            }
        })?;
    let porcelain = git_stdout(repo, &["status", "--porcelain"], "读取工作区状态失败")?;
    let head = source_head_sha(repo).ok();
    Ok(WorktreeStatus {
        branch,
        dirty: !porcelain.is_empty(),
        head,
    })
}

fn origin_main_sha(repo: &Path) -> Result<String, String> {
    let output = git_output(repo, &["fetch", "origin", "main"])?;
    if !output.status.success() {
        return Err(format!("git fetch 失败：{}", output.status));
    }
    let sha = git_stdout(
        repo,
        &["rev-parse", "refs/remotes/origin/main"],
        "读取 origin/main 失败",
    )?;
    if sha.is_empty() {
        return Err("origin/main 为空".into());
    }
    Ok(sha)
}

fn checkout_fetched_main(repo: &Path, target_sha: &str) -> Result<(), String> {
    if !matches!(target_sha.len(), 40 | 64) || !target_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("无效的目标提交 SHA".into());
    }
    let status = worktree_status(repo)?;
    if status.branch != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }
    if status.dirty {
        return Err("工作区不干净，跳过更新".into());
    }
    if status.head.as_deref().ok_or("读取源码提交失败：HEAD 为空")? != target_sha {
        let merge = git_output(repo, &["merge", "--ff-only", target_sha])?;
        if !merge.status.success() {
            return Err(format!("git merge --ff-only 失败：{}", merge.status));
        }
        let source_after = source_head_sha(repo)?;
        if source_after != target_sha {
            return Err(format!(
                "更新后源码提交不匹配：期望 {target_sha}，实际 {}",
                short_sha(&source_after)
            ));
        }
    }
    Ok(())
}

fn build_and_install(
    repo: &Path,
    head: &str,
    options: UpdateOptions,
    progress: &UpdateProgress,
) -> Result<String, String> {
    // 先做分支/脏检查，不在 main 或脏工作区立即拒绝，不浪费编译。
    let status = worktree_status(repo)?;
    if status.branch != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }
    if status.dirty {
        return Err("工作区不干净，跳过更新".into());
    }

    // fetch 与当前 HEAD 预编译并行，把网络等待藏进编译里。
    progress.stage(1, "拉取主线（与预编译并行）");
    let fetch_repo = repo.to_path_buf();
    let fetch = std::thread::spawn(move || origin_main_sha(&fetch_repo));
    let prebuilt = build_release(repo, options.progress);
    let sha = fetch
        .join()
        .map_err(|_| "git fetch 线程异常退出".to_string())??;
    checkout_fetched_main(repo, &sha)?;
    let head_after = source_head_sha(repo)?;

    progress.stage(2, "编译 release");
    let binary = if head_after != head {
        build_release(repo, options.progress)?
    } else {
        prebuilt?
    };

    progress.stage(3, "校验并安装");
    if source_head_sha(repo)? != sha {
        return Err("构建期间源码 HEAD 已变化，未安装".into());
    }
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = resolve_install_target(
        &current,
        std::env::var_os("PATH").as_deref(),
        OsStr::new(RUMI_BIN_NAME),
        &binary,
    )?;
    let installed = install_binary(&binary, &target)?;
    let version = short_sha(&sha);
    if installed {
        Ok(format!("已安装新版本（{version}），重启后生效"))
    } else {
        Ok(format!("已是当前版本（{version}），无需安装"))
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

fn is_executable_file(path: &Path) -> bool {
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

fn resolve_install_target(
    current_exe: &Path,
    path: Option<&OsStr>,
    binary_name: &OsStr,
    build_binary: &Path,
) -> Result<PathBuf, String> {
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

fn is_native_binary(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0; 4];
    if file.read_exact(&mut magic).is_err() {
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
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| format!("读取系统时间失败: {e}"))?
            .as_nanos()
    ));
    let result = (|| -> Result<(), String> {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rumi-update-test-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn built_release_path_extracts_rumi_bin() {
        let stdout = br#"{"reason":"build-script-executed"}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"name":"rumi","kind":["bin"]},"executable":"/tmp/target/release/rumi"}
{"reason":"build-finished","success":true}
"#;
        assert_eq!(
            built_release_path(stdout).unwrap(),
            PathBuf::from("/tmp/target/release/rumi")
        );
    }

    #[test]
    fn built_release_path_errors_when_missing() {
        let stdout = br#"{"reason":"build-finished","success":true}"#;
        assert!(built_release_path(stdout).is_err());
    }

    #[test]
    fn install_binary_skips_identical_and_replaces_changed() {
        let dir = temp_dir("install");
        let src = dir.join("src-rumi");
        let dst = dir.join("dst-rumi");
        std::fs::write(&src, b"\x7fELF-v1").unwrap();
        std::fs::write(&dst, b"\x7fELF-v1").unwrap();
        assert!(!install_binary(&src, &dst).unwrap());

        std::fs::write(&src, b"\x7fELF-v2-longer").unwrap();
        assert!(install_binary(&src, &dst).unwrap());
        assert_eq!(std::fs::read(&dst).unwrap(), b"\x7fELF-v2-longer");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_install_target_prefers_native_path_binary() {
        let dir = temp_dir("resolve");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let current = dir.join("current-rumi");
        let build = dir.join("build-rumi");
        let on_path = bin_dir.join("rumi");
        std::fs::write(&current, b"\x7fELF-old").unwrap();
        std::fs::write(&build, b"\x7fELF-new").unwrap();
        std::fs::write(&on_path, b"\x7fELF-path").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&on_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&on_path, perms).unwrap();
        }
        let target =
            resolve_install_target(&current, Some(bin_dir.as_os_str()), OsStr::new("rumi"), &build)
                .unwrap();
        assert_eq!(target, std::fs::canonicalize(&on_path).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exe_repo_candidate_finds_repo_from_target_binary() {
        let dir = temp_dir("exe-repo");
        let bin = dir.join("target").join("release").join("rumi");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"rumi\"\n").unwrap();
        std::fs::write(&bin, b"bin").unwrap();

        let expected = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(exe_repo_candidate(&bin), Some(expected));

        let standalone = dir.join("bin").join("rumi");
        std::fs::create_dir_all(standalone.parent().unwrap()).unwrap();
        std::fs::write(&standalone, b"bin").unwrap();
        assert_eq!(exe_repo_candidate(&standalone), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
