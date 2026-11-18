use std::path::Path;
use std::process::Command;

pub(crate) fn is_repository_card(text: &str) -> bool {
    ["【修复卡】", "【代码修改卡】"]
        .iter()
        .any(|header| text.trim_start().starts_with(header))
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

pub(crate) fn preflight(repo: &Path) -> Result<(), String> {
    let branch = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch != b"main\n" {
        return Err("rumi 自身修改须在主目录 main 执行，不自动切换分支".into());
    }
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let common = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if git_dir != common {
        return Err("rumi 自身修改不在 worktree 执行，请使用主目录 main".into());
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
    preflight(repo)?;
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("提交回执须使用完整 Git SHA".into());
    }
    let subject = git(repo, &["show", "-s", "--format=%s", sha])?;
    let subject = std::str::from_utf8(&subject).map_err(|_| "提交标题不是 UTF-8")?;
    if subject.trim_end() != message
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
    git(repo, &["merge-base", "--is-ancestor", sha, "HEAD"])?;
    git(
        repo,
        &[
            "merge-base",
            "--is-ancestor",
            sha,
            "refs/remotes/origin/main",
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(repo: &Path, args: &[&str]) -> String {
        String::from_utf8(git(repo, args).unwrap())
            .unwrap()
            .trim()
            .into()
    }

    fn fixture() -> std::path::PathBuf {
        let repo = crate::test_util::scratch();
        command(&repo, &["init", "--initial-branch=main"]);
        command(&repo, &["config", "user.name", "Fiction"]);
        command(&repo, &["config", "user.email", "fiction@example.invalid"]);
        std::fs::write(repo.join("change.rs"), "before\n").unwrap();
        command(&repo, &["add", "change.rs"]);
        command(&repo, &["commit", "-m", "基线"]);
        command(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo
    }

    #[test]
    fn repo_policy_preflight_rejects_branch_detached_and_linked_worktree() {
        let repo = fixture();
        preflight(&repo).unwrap();
        command(&repo, &["checkout", "-b", "fiction"]);
        assert!(preflight(&repo).unwrap_err().contains("main"));
        command(&repo, &["checkout", "--detach"]);
        assert!(preflight(&repo).is_err());
        let worktree = repo.join("linked");
        command(
            &repo,
            &["worktree", "add", worktree.to_str().unwrap(), "main"],
        );
        assert!(preflight(&worktree).unwrap_err().contains("worktree"));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn repo_policy_receipt_checks_real_subject_files_and_delivery() {
        let repo = fixture();
        std::fs::write(repo.join("change.rs"), "after\n").unwrap();
        command(&repo, &["add", "change.rs"]);
        let message = "修复(task-1)：定向验收通过";
        command(&repo, &["commit", "-m", message]);
        let sha = command(&repo, &["rev-parse", "HEAD"]);
        let files = vec!["change.rs".into()];
        assert!(verify_commit(&repo, "task-1", &sha, message, &files).is_err());
        command(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        verify_commit(&repo, "task-1", &sha, message, &files).unwrap();
        assert!(verify_commit(&repo, "task-1", &sha, "伪造 task-1", &files).is_err());
        assert!(verify_commit(&repo, "task-2", &sha, message, &files).is_err());
        assert!(verify_commit(&repo, "task-1", &sha, message, &["other.rs".into()]).is_err());
        command(
            &repo,
            &["commit", "--allow-empty", "-m", "fix(task-1): passed"],
        );
        let empty = command(&repo, &["rev-parse", "HEAD"]);
        assert!(
            verify_commit(&repo, "task-1", &empty, "fix(task-1): passed", &files)
                .unwrap_err()
                .contains("中文标题")
        );
        let empty_message = "修复(task-1)：伪造空提交";
        command(&repo, &["commit", "--allow-empty", "-m", empty_message]);
        let empty = command(&repo, &["rev-parse", "HEAD"]);
        assert!(
            verify_commit(&repo, "task-1", &empty, empty_message, &files)
                .unwrap_err()
                .contains("文件清单")
        );
        std::fs::remove_dir_all(repo).unwrap();
    }
}
