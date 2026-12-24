//! 仓库环境读取辅助：仅保留 AGENTS.md 注入、Git 公共目录与进程探活。
//! Git worktree 的创建、登记、分支合并与回收自动化已移除，由外部 shell 按需处理。

use std::path::{Path, PathBuf};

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
