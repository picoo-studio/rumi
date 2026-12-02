use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn is_repository_card(text: &str) -> bool {
    let _ = text;
    false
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
    let _ = state;
    false
}

pub(crate) fn task_worktree_path(repo_root: &Path, task_id: &str) -> Result<PathBuf, String> {
    if task_id.is_empty()
        || !task_id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return Err("任务 id 不是安全路径组件".into());
    }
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
    let data = crate::cli::data_dir(crate::data_dir().and_then(Path::to_str));
    prepare_with_data(repo_root, task_id, &data)
}

fn prepare_with_data(repo_root: &Path, task_id: &str, data: &Path) -> Result<PathBuf, String> {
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
    let _guard = WorktreeGuard::acquire(&repo_root)?;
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
        preflight(&worktree_dir, task_id)?;
        if !same_path(&common_dir(&worktree_dir)?, &common_dir(&repo_root)?) {
            return Err("已有 worktree 不属于当前主仓".into());
        }
    } else {
        let root = worktree_dir
            .parent()
            .ok_or("任务 worktree 路径无效".to_string())?;
        std::fs::create_dir_all(root)
            .map_err(|error| format!("创建任务 worktree 根目录失败：{error}"))?;
        let local_ref = format!("refs/heads/{branch_name}");
        let exists = git(&repo_root, &["show-ref", "--verify", "--quiet", &local_ref]).is_ok();
        let args = if exists {
            vec![
                "worktree",
                "add",
                worktree_dir.to_str().ok_or("路径不是 UTF-8")?,
                &branch_name,
            ]
        } else {
            vec![
                "worktree",
                "add",
                "-b",
                &branch_name,
                worktree_dir.to_str().ok_or("路径不是 UTF-8")?,
                &start_point,
            ]
        };
        git(&repo_root, &args)?;
    }

    if !has_remote_task {
        git(&worktree_dir, &["push", "-u", "origin", &branch_name])?;
    }
    preflight(&worktree_dir, task_id)?;
    register_worktree(&repo_root, task_id, data)?;
    Ok(worktree_dir)
}

fn common_dir(repo: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(git_text(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?)
    .map_err(|e| e.to_string())
}

pub(crate) fn cargo_target_dir(
    repo: &Path,
    home: &Path,
    explicit: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    if let Some(value) = explicit {
        return Ok(value.into());
    }
    use sha2::{Digest, Sha256};
    let common = common_dir(repo)?;
    let hash = format!(
        "{:x}",
        Sha256::digest(common.as_os_str().as_encoded_bytes())
    );
    Ok(home.join(".rumi/cargo-target").join(hash))
}

pub(crate) fn llm_cargo_target(repo: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(value) = std::env::var_os("CARGO_TARGET_DIR") {
        return Ok(Some(value.into()));
    }
    // Non-repository conversations retain their original environment.
    if !is_linked_worktree(repo).unwrap_or(false)
        || !git_text(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .is_ok_and(|branch| branch.starts_with("task/"))
    {
        return Ok(None);
    }
    let home = std::env::var_os("HOME").ok_or("缺少 HOME，无法解析共享编译目录")?;
    cargo_target_dir(repo, Path::new(&home), None).map(Some)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ManagedWorktree {
    task: String,
    repo: PathBuf,
    path: PathBuf,
    data: PathBuf,
}

struct WorktreeGuard(PathBuf);

impl WorktreeGuard {
    fn acquire(repo: &Path) -> Result<Self, String> {
        let path = common_dir(repo)?.join("rumi-worktree-lock");
        std::fs::create_dir(&path)
            .map_err(|e| format!("worktree 管理锁不可用（不自动移除已有锁）：{e}"))?;
        Ok(Self(path))
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn register_worktree(repo: &Path, task: &str, data: &Path) -> Result<(), String> {
    let record = ManagedWorktree {
        task: task.into(),
        repo: std::fs::canonicalize(repo).map_err(|e| e.to_string())?,
        path: std::fs::canonicalize(task_worktree_path(repo, task)?).map_err(|e| e.to_string())?,
        data: std::fs::canonicalize(data).map_err(|e| e.to_string())?,
    };
    let dir = common_dir(repo)?.join("rumi-worktrees");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{task}.json"));
    if path.exists() {
        let old: ManagedWorktree =
            serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if old.task != record.task
            || old.repo != record.repo
            || old.path != record.path
            || old.data != record.data
        {
            return Err("worktree 登记归属冲突，保留目录".into());
        }
        return Ok(());
    }
    std::fs::write(
        path,
        serde_json::to_vec(&record).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn prune_reason(repo: &Path, record: &ManagedWorktree, active: &[PathBuf]) -> Result<(), String> {
    if !same_path(repo, &record.repo)
        || !same_path(&task_worktree_path(repo, &record.task)?, &record.path)
        || same_path(repo, &record.path)
        || !same_path(&common_dir(repo)?, &common_dir(&record.path)?)
    {
        return Err("登记路径或仓库归属不符".into());
    }
    preflight(&record.path, &record.task)?;
    let snapshot = record
        .data
        .join("log/task")
        .join(format!("{}.json", record.task));
    let value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(snapshot).map_err(|e| format!("任务快照不可读：{e}"))?,
    )
    .map_err(|e| e.to_string())?;
    if value["id"].as_str() != Some(&record.task) {
        return Err("任务归属不符".into());
    }
    if !matches!(
        value["status"].as_str(),
        Some("done" | "cancelled" | "failed")
    ) {
        return Err("任务未终态".into());
    }
    if active
        .iter()
        .any(|path| std::fs::canonicalize(path).is_ok_and(|path| path.starts_with(&record.path)))
    {
        return Err("工作目录仍活跃".into());
    }
    if !git(
        &record.path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ],
    )?
    .is_empty()
    {
        return Err("有未提交或忽略文件".into());
    }
    let head = git_text(&record.path, &["rev-parse", "HEAD"])?;
    let refs = git_text(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    )?;
    if !refs
        .lines()
        .filter(|r| !r.ends_with("/HEAD"))
        .any(|remote| git(repo, &["merge-base", "--is-ancestor", &head, remote]).is_ok())
    {
        return Err("有未推提交（HEAD 未被远端跟踪分支包含）".into());
    }
    Ok(())
}

fn active_workdirs() -> Result<Vec<PathBuf>, String> {
    let output = Command::new("lsof")
        .args(["-d", "cwd", "-Fn"])
        .output()
        .map_err(|e| format!("无法检查活跃目录：{e}"))?;
    if !output.status.success() {
        return Err("无法完整检查活跃目录，保留全部 worktree".into());
    }
    let mut paths: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('n').map(PathBuf::from))
        .collect();
    paths.push(std::env::current_dir().map_err(|e| e.to_string())?);
    Ok(paths)
}

/// 在自己 worktree 内落地：rebase 到 origin/main 后推到远端，不碰主 checkout。
/// 多会话并行时主 checkout 只做 pull 与 build，避免互相抢占 merge。
pub(crate) fn land(repo: &Path) -> Result<String, String> {
    let root = PathBuf::from(git_text(repo, &["rev-parse", "--show-toplevel"])?);
    if !is_linked_worktree(&root)? {
        return Err("落地只能在任务 worktree 内执行；主 checkout 只做 pull 与 build，不做 merge".into());
    }
    let branch = git_text(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch == "main" {
        return Err("落地须在任务分支上执行，不能在 main 上".into());
    }
    if !git(&root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err("工作区有未提交改动，先提交再落地".into());
    }
    git(&root, &["fetch", "origin", "--prune"])?;
    let ahead = git_text(&root, &["rev-list", "--count", "origin/main..HEAD"])?;
    if ahead == "0" {
        return Ok(format!("{branch} 已在 origin/main 上，无需落地"));
    }
    if let Err(error) = git(&root, &["rebase", "origin/main"]) {
        let _ = git(&root, &["rebase", "--abort"]);
        return Err(format!(
            "{error}（已 abort）：与 origin/main 冲突，在该 worktree 内手动 rebase 后再落地"
        ));
    }
    git(&root, &["push", "origin", "HEAD:main"])?;
    let head = git_text(&root, &["rev-parse", "--short", "HEAD"])?;
    Ok(format!("{branch} 已落地 origin/main：{head}，{ahead} 个提交"))
}

pub(crate) fn worktree_entry(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!(
            "rumi worktree land\n  在当前任务 worktree 内 rebase 到 origin/main 并推远端；主 checkout 不做 merge。\nrumi worktree prune [--repo 主仓] [--apply]\n  默认只读；仅登记且终态、干净、已推且无活跃工作目录的 worktree 可移除。"
        );
        return Ok(());
    }
    if args[0] == "land" {
        if args.len() > 1 {
            return Err("land 不接受参数，须在当前任务 worktree 内执行".into());
        }
        println!("{}", land(&std::env::current_dir()?)?);
        return Ok(());
    }
    if args[0] != "prune" {
        return Err("未知 worktree 操作".into());
    }
    let mut repo = std::env::current_dir()?;
    let mut apply = false;
    let mut it = args[1..].iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--repo" => repo = it.next().ok_or("缺少 --repo 值")?.into(),
            "--apply" if !apply => apply = true,
            _ => return Err(format!("未知或重复参数 {arg}").into()),
        }
    }
    let repo = PathBuf::from(git_text(&repo, &["rev-parse", "--show-toplevel"])?);
    if is_linked_worktree(&repo)? {
        return Err("请用 --repo 指定主仓；不会清理主仓".into());
    }
    let _guard = if apply {
        Some(WorktreeGuard::acquire(&repo)?)
    } else {
        None
    };
    // Fresh remote refs are required only for deletion; dry-run never contacts the network.
    if apply {
        git(&repo, &["fetch", "--all", "--prune"])?;
    }
    let active = active_workdirs();
    let registry = common_dir(&repo)?.join("rumi-worktrees");
    let mut registered = Vec::new();
    let mut eligible = 0;
    let mut retained = 0;
    if registry.exists() {
        for entry in std::fs::read_dir(registry)? {
            let path = entry?.path();
            if path.extension().map_or(true, |ext| ext != "json") {
                continue;
            }
            let record: ManagedWorktree = match serde_json::from_slice(&std::fs::read(&path)?) {
                Ok(record) => record,
                Err(e) => {
                    println!("保留 {}：登记损坏 {e}", path.display());
                    retained += 1;
                    continue;
                }
            };
            if !record.path.exists() {
                continue;
            }
            registered.push(record.path.clone());
            let check = match &active {
                Ok(active) => prune_reason(&repo, &record, active),
                Err(e) => Err(e.clone()),
            };
            match check {
                Ok(()) => {
                    if apply {
                        prune_reason(&repo, &record, &active_workdirs()?)?;
                        git(
                            &repo,
                            &[
                                "worktree",
                                "remove",
                                record.path.to_str().ok_or("路径不是 UTF-8")?,
                            ],
                        )?;
                        std::fs::remove_file(path)?;
                    }
                    eligible += 1;
                    println!(
                        "{} {} {}",
                        if apply { "已清理" } else { "可清理" },
                        record.task,
                        record.path.display()
                    );
                }
                Err(e) => {
                    retained += 1;
                    println!("保留 {} {}：{e}", record.task, record.path.display());
                }
            }
        }
    }
    for line in git_text(&repo, &["worktree", "list", "--porcelain"])?.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            let path = Path::new(path);
            if !same_path(path, &repo) && !registered.iter().any(|r| same_path(path, r)) {
                retained += 1;
                println!("保留 {}：未登记，不能证明任务所有权", path.display());
            }
        }
    }
    println!(
        "{}：可清理 {eligible}，保留 {retained}（不含主仓；dry-run 使用本地远端引用）",
        if apply { "apply" } else { "dry-run" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        repo: PathBuf,
        data: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::current_dir()
                .unwrap()
                .join("target/repo-policy-tests")
                .join(format!(
                    "{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
            let repo = root.join("fictional-repo");
            let data = root.join("fictional-data");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            git(&repo, &["init", "-b", "main"]).unwrap();
            git(&repo, &["config", "user.name", "Fixture Bot"]).unwrap();
            git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
            std::fs::write(repo.join("file"), "initial").unwrap();
            git(&repo, &["add", "."]).unwrap();
            git(&repo, &["commit", "-m", "fixture"]).unwrap();
            let remote = root.join("fictional-remote.git");
            git(&repo, &["init", "--bare", remote.to_str().unwrap()]).unwrap();
            git(
                &repo,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            )
            .unwrap();
            git(&repo, &["push", "-u", "origin", "main"]).unwrap();
            Self { root, repo, data }
        }

        fn card(&self, task: &str, status: &str) -> PathBuf {
            let dir = self.data.join("log/task");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{task}.json")),
                serde_json::json!({"id":task,"status":status}).to_string(),
            )
            .unwrap();
            prepare_with_data(&self.repo, task, &self.data).unwrap()
        }

        fn record(&self, task: &str) -> ManagedWorktree {
            ManagedWorktree {
                task: task.into(),
                repo: self.repo.clone(),
                path: task_worktree_path(&self.repo, task).unwrap(),
                data: self.data.clone(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Only this test's fictional repository is removed.
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn shared_target_resolution_and_override() {
        let f = Fixture::new();
        let a = f.card("fictional-a", "running");
        let b = f.card("fictional-b", "running");
        let home = f.root.join("fictional-home");
        let target = cargo_target_dir(&a, &home, None).unwrap();
        assert_eq!(target, cargo_target_dir(&b, &home, None).unwrap());
        assert_eq!(target, cargo_target_dir(&f.repo, &home, None).unwrap());
        assert_eq!(
            cargo_target_dir(&a, &home, Some("custom-target".into())).unwrap(),
            PathBuf::from("custom-target")
        );
        let other = Fixture::new();
        assert_ne!(target, cargo_target_dir(&other.repo, &home, None).unwrap());
        assert!(task_worktree_path(&f.repo, "../escape").is_err());
    }

    #[test]
    fn repository_card_headers_no_longer_trigger_policy() {
        assert!(!is_repository_card("【修复卡】fictional"));
        assert!(!is_repository_card("【代码修改卡】fictional"));
        assert!(!is_repository_card_state(Some(
            r#"{"goal":"【修复卡】fictional"}"#
        )));
    }

    #[test]
    fn terminal_prune_and_ownership_guards() {
        let f = Fixture::new();
        for (task, status) in [
            ("fictional-done", "done"),
            ("fictional-cancelled", "cancelled"),
            ("fictional-failed", "failed"),
        ] {
            let path = f.card(task, status);
            let record = f.record(task);
            assert!(prune_reason(&f.repo, &record, &[]).is_ok());
            assert!(prune_reason(&f.repo, &record, &[path.clone()]).is_err());
            worktree_entry(&[
                "prune".into(),
                "--repo".into(),
                f.repo.to_str().unwrap().into(),
            ])
            .unwrap();
            assert!(path.exists());
            worktree_entry(&[
                "prune".into(),
                "--repo".into(),
                f.repo.to_str().unwrap().into(),
                "--apply".into(),
            ])
            .unwrap();
            assert!(!path.exists());
            assert!(f.repo.exists());
        }
        let path = f.card("fictional-running", "running");
        assert!(prune_reason(&f.repo, &f.record("fictional-running"), &[]).is_err());
        let mut record = f.record("fictional-running");
        record.path = f.repo.clone();
        assert!(prune_reason(&f.repo, &record, &[]).is_err());
        worktree_entry(&[
            "prune".into(),
            "--repo".into(),
            f.repo.to_str().unwrap().into(),
            "--apply".into(),
        ])
        .unwrap();
        assert!(path.exists());
    }

    #[test]
    fn retain_unpushed_dirty_and_resume_without_reset() {
        let f = Fixture::new();
        let task = "fictional-local";
        let path = f.card(task, "done");
        std::fs::write(path.join("file"), "local change").unwrap();
        assert!(prune_reason(&f.repo, &f.record(task), &[])
            .unwrap_err()
            .contains("未提交"));
        git(&path, &["add", "file"]).unwrap();
        git(&path, &["commit", "-m", "local only"]).unwrap();
        let head = git_text(&path, &["rev-parse", "HEAD"]).unwrap();
        assert!(prune_reason(&f.repo, &f.record(task), &[])
            .unwrap_err()
            .contains("未推"));
        prepare_with_data(&f.repo, task, &f.data).unwrap();
        assert_eq!(head, git_text(&path, &["rev-parse", "HEAD"]).unwrap());
        worktree_entry(&[
            "prune".into(),
            "--repo".into(),
            f.repo.to_str().unwrap().into(),
            "--apply".into(),
        ])
        .unwrap();
        assert!(path.exists());
        git(&path, &["push", "origin", &task_branch(task)]).unwrap();
        assert!(prune_reason(&f.repo, &f.record(task), &[]).is_ok());
        std::fs::write(path.join("untracked"), "keep").unwrap();
        assert!(prune_reason(&f.repo, &f.record(task), &[]).is_err());
        prepare_with_data(&f.repo, task, &f.data).unwrap();
        assert_eq!(
            std::fs::read_to_string(path.join("untracked")).unwrap(),
            "keep"
        );
        let _guard = WorktreeGuard::acquire(&f.repo).unwrap();
        assert!(WorktreeGuard::acquire(&f.repo).is_err());
    }

    #[test]
    fn land_pushes_from_task_worktree_and_refuses_main_checkout() {
        let f = Fixture::new();
        let path = f.card("fictional-land", "running");
        assert!(land(&f.repo).unwrap_err().contains("任务 worktree"));
        assert!(land(&path).unwrap().contains("无需落地"));
        std::fs::write(path.join("file"), "landed").unwrap();
        assert!(land(&path).unwrap_err().contains("未提交"));
        git(&path, &["add", "file"]).unwrap();
        git(&path, &["commit", "-m", "land fixture"]).unwrap();
        assert!(land(&path).unwrap().contains("已落地"));
        let head = git_text(&path, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            head,
            git_text(&f.repo, &["rev-parse", "refs/remotes/origin/main"]).unwrap()
        );
        assert_ne!(head, git_text(&f.repo, &["rev-parse", "main"]).unwrap());
    }

    #[test]
    fn land_aborts_conflicting_rebase_without_leaving_state() {
        let f = Fixture::new();
        let path = f.card("fictional-conflict", "running");
        std::fs::write(path.join("file"), "mine").unwrap();
        git(&path, &["add", "file"]).unwrap();
        git(&path, &["commit", "-m", "mine"]).unwrap();
        std::fs::write(f.repo.join("file"), "theirs").unwrap();
        git(&f.repo, &["add", "file"]).unwrap();
        git(&f.repo, &["commit", "-m", "theirs"]).unwrap();
        git(&f.repo, &["push", "origin", "main"]).unwrap();
        assert!(land(&path).unwrap_err().contains("已 abort"));
        assert!(git(&path, &["status", "--porcelain"]).unwrap().is_empty());
        assert!(git(&path, &["rev-parse", "--verify", "REBASE_HEAD"]).is_err());
    }
}
