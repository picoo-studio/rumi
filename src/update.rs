//! Shared CLI/TUI self-update: locate the primary repo via `current_exe()`, the install
//! marker beside the binary, or `cwd`; verify clean `main`, fetch + build `--release`, and atomically replace when needed.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RUMI_BIN_NAME: &str = "rumi";

/// 装在仓库外的二进制（如 `~/.local/libexec/rumi/rumi`）靠安装时写在它旁边的这行字找回主仓：
/// TUI 的 `/update` 用的是随手的工作目录，往往不在仓库里。
const REPO_MARKER: &str = "rumi.source-repo";

fn short_sha(sha: &str) -> &str { &sha[..sha.len().min(7)] }

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UpdateOptions { pub progress: bool }

fn stage(started: Option<Instant>, n: u8, msg: &str) {
    if let Some(s) = started { eprintln!("[{n}/3] {msg}（累计 {:.1} 秒）", s.elapsed().as_secs_f64()); }
}

pub(crate) fn run(options: UpdateOptions) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    run_at(&cwd, options)
}

pub(crate) fn run_at(cwd: &Path, options: UpdateOptions) -> Result<String, String> {
    let started = options.progress.then(Instant::now);
    let repo = primary_repo_root(cwd)?;
    ensure_clean_main(&repo)?;

    stage(started, 1, "拉取主线");
    let sha = origin_main_sha(&repo)?;
    checkout_fetched_main(&repo, &sha)?;

    stage(started, 2, "编译 release");
    let binary = build_release(&repo, options.progress)?;

    stage(started, 3, "校验并安装");
    if git_stdout(&repo, &["rev-parse", "HEAD"], "读取源码提交失败")? != sha {
        return Err("构建期间源码 HEAD 已变化，未安装".into());
    }
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let installed = install_binary(&binary, &current)?;
    let version = short_sha(&sha);
    Ok(if installed {
        format!("已安装新版本（{version}），重启后生效")
    } else {
        format!("已是当前版本（{version}），无需安装")
    })
}

/// 后台巡探主线有没有新提交，两条路取 OR：
/// - **快路（1s）**：读本地 `refs/remotes/origin/main`（本机 `git push` 那一瞬就改写；只读一个 41 字节的文件，无子进程、无网络）；
/// - **慢路（60s）**：`git ls-remote origin refs/heads/main`（别的机器推的提交靠它；本机 ref 陈旧时也靠它）。
///
/// 两条都与编进二进制的 `RUMI_GIT_SHA` 比短 sha；结论变了才给 UI 发消息，没网/找不到仓库当没更新。
/// 一个轻量线程、随进程退出，不占渲染帧。仓库根只解一次（`primary_repo_root` 会跑 git，不能每秒跑）。
const UPDATE_FIRST_DELAY: Duration = Duration::from_secs(2);
const UPDATE_LOCAL_EVERY: Duration = Duration::from_secs(1);
const UPDATE_REMOTE_EVERY: Duration = Duration::from_secs(60);

pub(crate) fn watch(cwd: &Path, tx: tokio::sync::mpsc::UnboundedSender<crate::turn::AgentMsg>) {
    let cwd = cwd.to_path_buf();
    std::thread::spawn(move || {
        let repo = primary_repo_root(&cwd).ok();
        let mut last = false;
        let mut remote_available = false;
        let mut since_remote = UPDATE_REMOTE_EVERY;   // 第一轮先跑一次 ls-remote
        std::thread::sleep(UPDATE_FIRST_DELAY);
        loop {
            if since_remote >= UPDATE_REMOTE_EVERY {
                remote_available = repo.as_deref().is_some_and(remote_available_at);
                since_remote = Duration::ZERO;
            }
            // 任一条路说主线比二进制新，底条就亮；两条都说一致才灭。
            let now = remote_available || repo.as_deref().is_some_and(local_origin_available);
            if now != last && tx.send(crate::turn::AgentMsg::UpdateAvailable(now)).is_err() { return; }
            last = now;
            std::thread::sleep(UPDATE_LOCAL_EVERY);
            since_remote += UPDATE_LOCAL_EVERY;
        }
    });
}

/// 慢路：问远端主线的 sha（解析不到仓库/没网 → 没更新）。
fn remote_available_at(repo: &Path) -> bool {
    let Ok(out) = git_output(repo, &["ls-remote", "origin", "refs/heads/main"]) else { return false; };
    if !out.status.success() { return false; }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(sha) = stdout.split_whitespace().next() else { return false; };
    newer_main(sha, env!("RUMI_GIT_SHA"))
}

/// 快路：本地 `refs/remotes/origin/main` 的 sha（本机 `git push` 后 ≤1s 就能看到；被打包进 `packed-refs` 时读不到 →
/// 当没更新，交给 60s 的慢路）。
fn local_origin_available(repo: &Path) -> bool {
    let Ok(sha) = std::fs::read_to_string(repo.join(".git").join("refs/remotes/origin/main")) else { return false; };
    newer_main(sha.trim(), env!("RUMI_GIT_SHA"))
}

/// 远端主线 sha 与本地构建 sha 不同就算有新提交；本地构建 sha 不是真 sha（`local`）时不猜。
fn newer_main(remote_sha: &str, local_sha: &str) -> bool {
    !local_sha.is_empty() && local_sha != "local" && !local_sha.starts_with(short_sha(remote_sha))
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git").args(args).current_dir(cwd).output()
        .map_err(|e| format!("git 执行失败：{e}"))
}

fn git_stdout(cwd: &Path, args: &[&str], err_label: &str) -> Result<String, String> {
    let out = git_output(cwd, args)?;
    if !out.status.success() { return Err(format!("{err_label}：{}", out.status)); }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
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
    if let Some(root) = std::env::current_exe().ok()
        .and_then(|e| exe_repo_candidate(&e).or_else(|| repo_from_marker(&e)))
        .and_then(|c| primary_repo_root_at(&c).ok())
    { return Ok(root); }
    primary_repo_root_at(cwd)
}

fn marker_path(bin: &Path) -> Option<PathBuf> {
    Some(bin.parent()?.join(REPO_MARKER))
}

/// 读安装时记下的主仓位置；文件没了或仓库已不在本地就当作没有。
fn repo_from_marker(bin: &Path) -> Option<PathBuf> {
    let root = PathBuf::from(std::fs::read_to_string(marker_path(bin)?).ok()?.trim());
    (root.join("Cargo.toml").is_file() && root.join(".git").exists()).then_some(root)
}

fn write_marker(bin: &Path, repo: &Path) {
    if let Some(path) = marker_path(bin) {
        let _ = std::fs::write(path, repo.display().to_string());
    }
}

fn primary_repo_root_at(cwd: &Path) -> Result<PathBuf, String> {
    let raw = git_stdout(cwd, &["rev-parse", "--git-common-dir"], "定位主仓 git 目录失败")?;
    let p = PathBuf::from(&raw);
    let common = std::fs::canonicalize(if p.is_absolute() { p } else { cwd.join(p) })
        .map_err(|e| format!("解析 git 目录失败（{raw}）：{e}"))?;
    if common.file_name() == Some(OsStr::new(".git")) {
        if let Some(parent) = common.parent() { return Ok(parent.to_path_buf()); }
    }
    git_stdout(cwd, &["rev-parse", "--show-toplevel"], "定位仓库根目录失败").map(PathBuf::from)
}

fn ensure_clean_main(repo: &Path) -> Result<String, String> {
    let br = git_output(repo, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    if !br.status.success() || String::from_utf8_lossy(&br.stdout).trim() != "main" {
        return Err("主仓目录不在 main，跳过更新".into());
    }
    if !git_stdout(repo, &["status", "--porcelain"], "读取工作区状态失败")?.is_empty() {
        return Err("工作区不干净，跳过更新".into());
    }
    let head = git_stdout(repo, &["rev-parse", "HEAD"], "读取源码提交失败")?;
    if head.is_empty() { return Err("HEAD 为空".into()); }
    Ok(head)
}

fn origin_main_sha(repo: &Path) -> Result<String, String> {
    let out = git_output(repo, &["fetch", "origin", "main"])?;
    if !out.status.success() { return Err(format!("git fetch 失败：{}", out.status)); }
    let sha = git_stdout(repo, &["rev-parse", "refs/remotes/origin/main"], "读取 origin/main 失败")?;
    if sha.is_empty() { return Err("origin/main 为空".into()); }
    Ok(sha)
}

fn checkout_fetched_main(repo: &Path, target_sha: &str) -> Result<(), String> {
    if !matches!(target_sha.len(), 40 | 64) || !target_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("无效的目标提交 SHA".into());
    }
    if ensure_clean_main(repo)? != target_sha {
        let merge = git_output(repo, &["merge", "--ff-only", target_sha])?;
        if !merge.status.success() { return Err(format!("git merge --ff-only 失败：{}", merge.status)); }
        let after = git_stdout(repo, &["rev-parse", "HEAD"], "读取源码提交失败")?;
        if after != target_sha {
            return Err(format!("更新后源码提交不匹配：期望 {target_sha}，实际 {}", short_sha(&after)));
        }
    }
    Ok(())
}

fn build_release(cwd: &Path, show_progress: bool) -> Result<PathBuf, String> {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--release", "--message-format=json-render-diagnostics"]).current_dir(cwd);
    if show_progress { cmd.stderr(Stdio::inherit()); }
    let build = cmd.output().map_err(|e| format!("cargo 执行失败：{e}"))?;
    if !build.status.success() { return Err(format!("cargo build --release 失败：{}", build.status)); }
    built_release_path(&build.stdout)
}

fn built_release_path(output: &[u8]) -> Result<PathBuf, String> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "reason", rename_all = "kebab-case")]
    enum Msg { CompilerArtifact { target: Target, executable: Option<PathBuf> }, #[serde(other)] Other }
    #[derive(serde::Deserialize)]
    struct Target { name: String, kind: Vec<String> }

    let mut path = None;
    for line in output.split(|&b| b == b'\n').filter(|l| l.starts_with(b"{")) {
        if let Msg::CompilerArtifact { target, executable: Some(exe) } =
            serde_json::from_slice::<Msg>(line).map_err(|e| format!("读取 Cargo 构建结果失败：{e}"))?
        {
            if target.name == RUMI_BIN_NAME && target.kind.iter().any(|k| k == "bin") {
                if path.as_ref().is_some_and(|p| p != &exe) { return Err("Cargo 返回多个 Rumi 可执行产物".into()); }
                path = Some(exe);
            }
        }
    }
    path.ok_or_else(|| "Cargo 未返回 Rumi 可执行产物".into())
}

fn install_binary(source: &Path, target: &Path) -> Result<bool, String> {
    let src = std::fs::canonicalize(source).map_err(|e| format!("解析编译产物失败: {e}"))?;
    let dst = std::fs::canonicalize(target).map_err(|e| format!("解析安装目标失败: {e}"))?;
    if src == dst { return Ok(false); }
    let parent = dst.parent().ok_or_else(|| "安装目标没有父目录".to_string())?;
    let meta = std::fs::metadata(&dst).map_err(|e| format!("读取安装目标权限失败: {e}"))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let temp = parent.join(format!(".rumi-update-{}-{nanos}", std::process::id()));
    let res = (|| -> Result<(), String> {
        let mut input = std::fs::File::open(&src).map_err(|e| e.to_string())?;
        let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
        io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
        output.set_permissions(meta.permissions()).map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &dst).map_err(|e| e.to_string())
    })();
    if res.is_err() { let _ = std::fs::remove_file(&temp); }
    res.map_err(|e| format!("原子替换 {} 失败: {e}", dst.display()))?;
    if let Some(repo) = exe_repo_candidate(&src) {
        write_marker(&dst, &repo);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_origin_ref_fast_path_reads_the_sha_and_falls_back_to_no_update() {
        let repo = temp_dir("fast-path");
        assert!(!local_origin_available(&repo), "读不到 ref（没 push 过/被打包）→ 交给慢路");
        let ref_file = repo.join(".git/refs/remotes/origin/main");
        std::fs::create_dir_all(ref_file.parent().unwrap()).unwrap();
        std::fs::write(&ref_file, "0000000000000000000000000000000000000000\n").unwrap();
        assert!(local_origin_available(&repo), "ref 与构建 sha 不同 → 立即亮");
        std::fs::write(&ref_file, format!("{}deadbeef\n", env!("RUMI_GIT_SHA"))).unwrap();
        assert!(!local_origin_available(&repo), "ref 前缀就是二进制构建 sha → 不亮");
    }

    #[test]
    fn newer_main_compares_short_shas_and_ignores_non_sha_builds() {
        let remote = "313c092f00000000000000000000000000000000";
        assert!(newer_main(remote, "d1f381c1"), "远端比二进制新 → 有更新");
        assert!(!newer_main(remote, "313c092"), "短 sha 前缀一致 → 没更新");
        assert!(!newer_main(remote, "local"), "构建时没拿到真 sha 就不猜");
        assert!(!newer_main(remote, ""));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("rumi-update-test-{name}-{n}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn extracts_release_binary_and_finds_repo_from_exe() {
        let ok = br#"{"reason":"compiler-artifact","target":{"name":"rumi","kind":["bin"]},"executable":"/tmp/target/release/rumi"}"#;
        assert_eq!(built_release_path(ok).unwrap(), PathBuf::from("/tmp/target/release/rumi"));
        assert!(built_release_path(br#"{"reason":"build-finished","success":true}"#).is_err());

        let dir = temp_dir("exe-repo");
        let bin = dir.join("target/release/rumi");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"rumi\"\n").unwrap();
        std::fs::write(&bin, b"bin").unwrap();
        assert_eq!(exe_repo_candidate(&bin), Some(std::fs::canonicalize(&dir).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_round_trips_the_repo_next_to_the_binary() {
        let dir = temp_dir("marker");
        let bin = dir.join("libexec/rumi");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, b"bin").unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"rumi\"\n").unwrap();
        assert_eq!(repo_from_marker(&bin), None, "no marker yet");
        write_marker(&bin, &repo);
        assert_eq!(repo_from_marker(&bin), Some(repo.clone()), "marker points at the repo");
        std::fs::remove_dir_all(&repo).unwrap();
        assert_eq!(repo_from_marker(&bin), None, "a stale marker is ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_binary_replaces_atomically_and_skips_same_path() {
        let dir = temp_dir("install");
        let (src, dst) = (dir.join("src-rumi"), dir.join("dst-rumi"));
        std::fs::write(&src, b"v2").unwrap();
        std::fs::write(&dst, b"v1").unwrap();
        assert!(!install_binary(&src, &src).unwrap());
        assert!(install_binary(&src, &dst).unwrap());
        assert_eq!(std::fs::read(&dst).unwrap(), b"v2");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
