//! 仓库环境读取辅助：仅保留 AGENTS.md 注入、Git 公共目录与进程探活。
//! Git worktree 的创建、登记、分支合并与回收自动化已移除，由外部 shell 按需处理。

use std::path::{Path, PathBuf};
use std::time::Duration;

fn git_text(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("运行 git 失败：{error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n').to_string())
}

/// Git 公共目录的绝对路径（用于同仓 worktree 共享目录与设备发现）。
pub(crate) fn absolute_common_dir(repo: &Path) -> Result<PathBuf, String> {
    let text = git_text(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let path = Path::new(&text);
    if text.is_empty() || !path.is_absolute() {
        return Err("Git 未返回有效的公共目录绝对路径".into());
    }
    Ok(path.to_path_buf())
}

/// `cwd` 所在仓库根目录的 `AGENTS.md` 正文；不在仓库里或为空时返回 None。
pub(crate) fn agents_md(cwd: &Path) -> Option<String> {
    let root = git_text(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    if root.is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(Path::new(&root).join("AGENTS.md")).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// 进程探活：查不到就按活处理，绝不冒删活锁。PID 复用只会把死锁误判为活。
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    let output = if cfg!(windows) {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
    } else {
        std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "pid="])
            .output()
    };
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|token| token == pid.to_string()),
        Err(_) => true,
    }
}

fn cargo_target_dir(home: &Path, common: &Path) -> PathBuf {
    let hash = crate::sha256_hex(common.as_os_str().as_encoded_bytes());
    home.join(".rumi/runtime/cargo-target").join(hash)
}

/// 主仓与全部任务 worktree 共用的编译目录（与 llm_cargo_target 同一哈希），不要求当前在 task/ 分支。
pub(crate) fn shared_cargo_target(repo: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let common = std::fs::canonicalize(absolute_common_dir(repo).ok()?).ok()?;
    Some(cargo_target_dir(Path::new(&home), &common))
}

/// cargo 只增不删：deps/incremental 随任务分支与特征组合无限膨胀。
/// 删除最近一次写入早于 max_age 的产物条目；缺失的产物 cargo 会按需重建。
/// 只动 debug/release 下的四类产物子目录，不碰最终二进制和其他文件。返回释放的字节数。
pub(crate) fn prune_stale_build_artifacts(target: &Path, max_age: Duration) -> u64 {
    let Some(deadline) = std::time::SystemTime::now().checked_sub(max_age) else {
        return 0;
    };
    let mut freed = 0;
    for profile in ["debug", "release"] {
        for kind in ["deps", "build", ".fingerprint", "incremental"] {
            let dir = target.join(profile).join(kind);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let (newest, size) = newest_write(&path);
                if newest.is_some_and(|time| time < deadline) {
                    let removed = if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    if removed.is_ok() {
                        freed += size;
                    }
                }
            }
        }
    }
    freed
}

/// 条目内最新的写入时间与其文件总字节数；符号链接不跟随，只当叶子。
fn newest_write(path: &Path) -> (Option<std::time::SystemTime>, u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (None, 0);
    };
    let mut newest = meta.modified().ok();
    let mut size = if meta.is_file() { meta.len() } else { 0 };
    if meta.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let (time, bytes) = newest_write(&entry.path());
                newest = match (newest, time) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                size += bytes;
            }
        }
    }
    (newest, size)
}

/// update 编译前清理主仓 target 与任务共享编译目录里的过期产物，尽力而为。
pub(crate) fn prune_build_caches(repo: &Path) -> u64 {
    const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    let local = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            if dir.is_relative() { repo.join(dir) } else { dir }
        }
        None => repo.join("target"),
    };
    let mut targets = vec![local];
    if let Some(shared) = shared_cargo_target(repo) {
        if !targets.contains(&shared) {
            targets.push(shared);
        }
    }
    targets
        .iter()
        .map(|target| prune_stale_build_artifacts(target, MAX_AGE))
        .sum()
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    fn fake_target(root: &Path) -> PathBuf {
        let target = root.join("target");
        for path in [
            "debug/deps/old.rlib",
            "debug/incremental/session/old.bin",
            "debug/.fingerprint/old/hash.json",
            "debug/build/old/out.rs",
            "release/deps/old.rlib",
            "debug/rumi",
        ] {
            let path = target.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"artifact bytes").unwrap();
        }
        target
    }

    #[test]
    fn prune_keeps_everything_when_nothing_is_older_than_max_age() {
        let root = std::env::temp_dir().join(format!("rumi-prune-keep-{}", rumi_core::protocol::nid()));
        let target = fake_target(&root);
        assert_eq!(prune_stale_build_artifacts(&target, Duration::MAX), 0);
        assert!(target.join("debug/deps/old.rlib").exists());
        assert!(target.join("debug/incremental/session/old.bin").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prune_removes_only_stale_artifact_subdirs_and_reports_freed_bytes() {
        let root = std::env::temp_dir().join(format!("rumi-prune-drop-{}", rumi_core::protocol::nid()));
        let target = fake_target(&root);
        let freed = prune_stale_build_artifacts(&target, Duration::ZERO);
        assert_eq!(freed, 5 * 14);
        for path in [
            "debug/deps",
            "debug/incremental",
            "debug/.fingerprint",
            "debug/build",
            "release/deps",
        ] {
            assert!(target.join(path).read_dir().unwrap().next().is_none(), "{path}");
        }
        // 最终二进制不在清理范围内。
        assert!(target.join("debug/rumi").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prune_missing_target_is_a_noop() {
        let root = std::env::temp_dir().join(format!("rumi-prune-missing-{}", rumi_core::protocol::nid()));
        assert_eq!(prune_stale_build_artifacts(&root.join("absent"), Duration::ZERO), 0);
    }
}
