use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn is_repository_card(text: &str) -> bool {
    ["【修复卡】", "【代码修改卡】"]
        .iter()
        .any(|header| text.trim_start().starts_with(header))
}

pub(crate) fn task_branch(task_id: &str) -> String {
    format!("task/{task_id}")
}

pub(crate) fn task_id_from_state(state: Option<&str>) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(state?).ok()?;
    let id = value["id"].as_str()?.trim();
    (!id.is_empty()).then(|| id.to_string())
}

pub(crate) fn is_repository_card_state(state: Option<&str>) -> bool {
    let Some(state) = state else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(state) else {
        return false;
    };
    ["goal", "original_request", "task", "title"]
        .iter()
        .filter_map(|field| value[*field].as_str())
        .any(is_repository_card)
}

pub(crate) fn task_worktree_path(repo_root: &Path, task_id: &str) -> Result<PathBuf, String> {
    let name = repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or("主仓目录无效：无法推导 worktree 根目录".to_string())?;
    let parent = repo_root
        .parent()
        .ok_or("主仓目录无效：无法推导父目录".to_string())?;
    Ok(parent.join(format!("{name}-worktrees")).join(task_id))
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("--no-pager")
        .current_dir(repo)
        .args(args)
        .output()
        .map_err(|error| format!("仓库校验无法执行 Git：{error}"))?;
    if !output.status.success() {
        return Err(format!("仓库校验未通过：git {}", args.join(" ")));
    }
    Ok(output.stdout)
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git(repo, args)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Git 输出不是 UTF-8".to_string())?;
    Ok(text.trim().to_string())
}

fn is_linked_worktree(repo: &Path) -> Result<bool, String> {
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let common = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(git_dir != common)
}

fn same_path(left: &Path, right: &Path) -> bool {
    let canon = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon(left) == canon(right)
}

pub(crate) fn preflight(repo: &Path, task_id: &str) -> Result<(), String> {
    let expected = task_branch(task_id);
    let branch = git_text(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch != expected {
        return Err(format!(
            "仓库卡须在独立 worktree 的 {expected} 分支执行，当前是 {branch}"
        ));
    }
    if !is_linked_worktree(repo)? {
        return Err("仓库卡须在独立 worktree 执行，不能复用主目录".into());
    }
    Ok(())
}

pub(crate) fn verify_commit(
    repo: &Path,
    task: &str,
    sha: &str,
    message: &str,
    files: &[String],
) -> Result<(), String> {
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("提交回执须使用完整 Git SHA".into());
    }
    let _ = git(repo, &["fetch", "origin", "--prune"]);
    let subject = git_text(repo, &["show", "-s", "--format=%s", sha])?;
    if subject != message
        || !message.contains(task)
        || !message
            .chars()
            .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
    {
        return Err("提交回执须匹配真实中文标题并包含任务卡号".into());
    }
    let changed = git(
        repo,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-z",
            sha,
        ],
    )?;
    let mut actual = changed
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            std::str::from_utf8(path)
                .map(str::to_string)
                .map_err(|_| "提交路径不是 UTF-8".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut reported = files.to_vec();
    actual.sort();
    reported.sort();
    if actual.is_empty() || actual != reported {
        return Err("提交回执文件清单与真实提交不一致".into());
    }
    git(
        repo,
        &[
            "merge-base",
            "--is-ancestor",
            sha,
            "refs/remotes/origin/main",
        ],
    )
    .map_err(|_| "未推送到 origin/main 的改动不算进度，不能标 done".to_string())?;
    Ok(())
}

pub(crate) fn prepare_task_worktree(repo_root: &Path, task_id: &str) -> Result<PathBuf, String> {
    let repo_root = PathBuf::from(git_text(repo_root, &["rev-parse", "--show-toplevel"])?);
    if is_linked_worktree(&repo_root)? {
        return Err("接仓库卡须从主仓目录建立独立 worktree，不能以已有 worktree 当主仓".into());
    }
    let branch = git_text(&repo_root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch != "main" {
        return Err(format!(
            "主仓目录须保持 main，当前是 {branch}，主仓只用于 pull 和 build"
        ));
    }
    git(&repo_root, &["fetch", "origin", "--prune"])?;
    git(
        repo_root.as_path(),
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/remotes/origin/main",
        ],
    )
    .map_err(|_| "主仓缺少 origin/main，无法建立任务分支".to_string())?;

    let branch_name = task_branch(task_id);
    let remote_task = format!("refs/remotes/origin/{branch_name}");
    let has_remote_task = git(
        &repo_root,
        &["show-ref", "--verify", "--quiet", &remote_task],
    )
    .is_ok();
    let start_point = if has_remote_task {
        format!("origin/{branch_name}")
    } else {
        "origin/main".to_string()
    };

    let worktree_dir = task_worktree_path(&repo_root, task_id)?;
    if worktree_dir.exists() {
        let existing_root = git_text(&worktree_dir, &["rev-parse", "--show-toplevel"])?;
        if !same_path(Path::new(&existing_root), &worktree_dir) {
            return Err(format!(
                "已有路径 {} 不是预期的任务 worktree",
                worktree_dir.display()
            ));
        }
        git(
            &worktree_dir,
            &["checkout", "-B", &branch_name, &start_point],
        )?;
    } else {
        let root = worktree_dir
            .parent()
            .ok_or("任务 worktree 路径无效".to_string())?;
        std::fs::create_dir_all(root)
            .map_err(|error| format!("创建任务 worktree 根目录失败：{error}"))?;
        git(
            &repo_root,
            &[
                "worktree",
                "add",
                "-B",
                &branch_name,
                &worktree_dir.to_string_lossy(),
                &start_point,
            ],
        )?;
    }

    if !has_remote_task {
        git(&worktree_dir, &["push", "-u", "origin", &branch_name])?;
    }
    preflight(&worktree_dir, task_id)?;
    Ok(worktree_dir)
}
