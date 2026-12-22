use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub(crate) fn task_branch(task_id: &str) -> String {
    format!("task/{task_id}")
}

pub(crate) fn task_worktree_path(repo_root: &Path, task_id: &str) -> Result<PathBuf, String> {
    if task_id.is_empty()
        || !task_id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return Err("任务 id 不是安全路径组件".into());
    }
    Ok(repo_root.join(".worktrees").join(task_id))
}

/// 旧布局：worktree 曾建在主仓父目录 `<name>-worktrees/<task>` 下。
/// 仅用于让已登记的旧目录仍能被 prune 认出归属（不清它就永远堆着），不再用于新建。
fn legacy_task_worktree_path(repo_root: &Path, task_id: &str) -> Option<PathBuf> {
    let name = repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())?;
    Some(
        repo_root
            .parent()?
            .join(format!("{name}-worktrees"))
            .join(task_id),
    )
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("--no-pager")
        // 诊断信息要可核对：固定英文 stderr，避免本机 locale 把报错翻成别的语言。
        .env("LC_ALL", "C")
        .current_dir(repo)
        .args(args)
        .output()
        .map_err(|error| format!("仓库校验无法执行 Git：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!("：{stderr}")
        };
        return Err(format!(
            "仓库校验未通过：git {}（cwd={}）{detail}",
            args.join(" "),
            repo.display()
        ));
    }
    Ok(output.stdout)
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git(repo, args)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Git 输出不是 UTF-8".to_string())?;
    Ok(text.trim().to_string())
}

/// fetch 重试间隔：3 次重试、递增等待，合计 17s（不含 git 自身耗时），上限有界。
const FETCH_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// 仓库校验里唯一走网络的步骤是 fetch：本机 SSH 走代理隧道时可能被中途掐断
/// （Connection closed / early EOF 等瞬时故障）。仅网络类错误重试；认证、权限、
/// 仓库或分支不存在等非网络错误立即失败。重试耗尽仍失败时保留原报错格式并
/// 追加已重试次数；绝不跳过校验或拿陈旧 origin/main 继续。
fn git_fetch(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    fetch_with_retry(|| git(repo, args), std::thread::sleep, FETCH_RETRY_DELAYS)
}

fn fetch_with_retry(
    mut run: impl FnMut() -> Result<Vec<u8>, String>,
    mut sleep: impl FnMut(Duration),
    delays: &[Duration],
) -> Result<Vec<u8>, String> {
    let mut retried = 0usize;
    loop {
        match run() {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                if retried >= delays.len() || !is_transient_network_error(&error) {
                    return Err(if retried > 0 {
                        format!("{error}（已重试 {retried} 次）")
                    } else {
                        error
                    });
                }
                sleep(delays[retried]);
                retried += 1;
            }
        }
    }
}

/// 网络/连接类瞬时故障判定。先排除认证、权限、仓库不存在等重试无意义的错误
/// （SSH 认证失败也常以连接关闭的形式出现），再匹配连接类标志。
fn is_transient_network_error(error: &str) -> bool {
    const FATAL: &[&str] = &[
        "authentication failed",
        "permission denied",
        "access denied",
        "repository not found",
        "could not read username",
        "terminal prompts disabled",
        "invalid username or password",
        "does not appear to be a git repository",
    ];
    const TRANSIENT: &[&str] = &[
        "connection closed",
        "connection reset",
        "connection refused",
        "connection timed out",
        "connection aborted",
        "operation timed out",
        "could not resolve host",
        "temporary failure in name resolution",
        "network is unreachable",
        "no route to host",
        "failed to connect",
        "ssh: connect to host",
        "ssh_exchange_identification",
        "early eof",
        "unexpected disconnect",
        "rpc failed",
    ];
    let lower = error.to_lowercase();
    !FATAL.iter().any(|marker| lower.contains(marker))
        && TRANSIENT.iter().any(|marker| lower.contains(marker))
}

const ABS_COMMON_DIR: &[&str] = &["rev-parse", "--path-format=absolute", "--git-common-dir"];

pub(crate) fn absolute_common_dir(repo: &Path) -> Result<PathBuf, String> {
    let bytes = git(repo, ABS_COMMON_DIR)?;
    let path = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or("Git 未返回有效的公共目录绝对路径")?;
    Ok(path.to_path_buf())
}

fn linked_common_dir(repo: &Path) -> Result<Option<Vec<u8>>, String> {
    let output = git(
        repo,
        &[
            "rev-parse",
            "--absolute-git-dir",
            "--path-format=absolute",
            "--git-common-dir",
        ],
    )?;
    if let Some(lines) = output.strip_suffix(b"\n") {
        let mut dirs = lines.split(|&byte| byte == b'\n');
        if let (Some(local), Some(common), None) = (dirs.next(), dirs.next(), dirs.next()) {
            if !local.is_empty() && !common.is_empty() {
                return Ok((local != common).then(|| common.to_vec()));
            }
        }
    }
    // Paths may contain newlines; separate queries preserve the original byte comparison.
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let common = git(repo, ABS_COMMON_DIR)?;
    Ok((git_dir != common).then_some(common))
}

fn is_linked_worktree(repo: &Path) -> Result<bool, String> {
    linked_common_dir(repo).map(|common| common.is_some())
}

fn same_path(left: &Path, right: &Path) -> bool {
    let canon = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon(left) == canon(right)
}

/// 进程 cwd 不在任何 Git 工作树里（或目录已被删除）时，回落到可执行文件所在仓库，
/// 与更新检查的取仓口径一致；cwd 本身在仓库里时始终以 cwd 为准。
fn resolve_repo_root(cwd: &Path) -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    repo_root_with_fallback(cwd, exe_dir.as_deref())
}

fn repo_root_with_fallback(cwd: &Path, exe_dir: Option<&Path>) -> Result<PathBuf, String> {
    let error = match git_text(cwd, &["rev-parse", "--show-toplevel"]) {
        Ok(root) => return Ok(PathBuf::from(root)),
        Err(error) => error,
    };
    if let Some(root) = exe_dir
        .and_then(|dir| git_text(dir, &["rev-parse", "--show-toplevel"]).ok())
        .filter(|root| !root.is_empty())
    {
        return Ok(PathBuf::from(root));
    }
    Err(error)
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

pub(crate) fn prepare_task_worktree(repo_root: &Path, task_id: &str) -> Result<PathBuf, String> {
    let data = crate::cli::data_dir(crate::data_dir().and_then(Path::to_str));
    prepare_with_data(repo_root, task_id, &data)
}

pub(crate) fn prepare_local_task_worktree(
    cwd: &Path,
    task_id: &str,
    data: &Path,
) -> Result<PathBuf, String> {
    let repo_root = resolve_repo_root(cwd)?;
    if is_linked_worktree(&repo_root)? {
        preflight(&repo_root, task_id)?;
        return Ok(repo_root);
    }
    let _guard = WorktreeGuard::acquire(&repo_root)?;
    let dir = ensure_task_worktree(&repo_root, task_id, "refs/heads/main")?;
    register_worktree(&repo_root, task_id, data)?;
    Ok(dir)
}

fn prepare_with_data(repo_root: &Path, task_id: &str, data: &Path) -> Result<PathBuf, String> {
    let repo_root = resolve_repo_root(repo_root)?;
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
    git_fetch(&repo_root, &["fetch", "origin", "--prune"])?;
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

    let worktree_dir = ensure_task_worktree(&repo_root, task_id, &start_point)?;
    if !has_remote_task {
        git(&worktree_dir, &["push", "-u", "origin", &branch_name])?;
    }
    register_worktree(&repo_root, task_id, data)?;
    Ok(worktree_dir)
}

fn ensure_task_worktree(
    repo_root: &Path,
    task_id: &str,
    start_point: &str,
) -> Result<PathBuf, String> {
    let branch_name = task_branch(task_id);
    let worktree_dir = task_worktree_path(repo_root, task_id)?;
    if worktree_dir.exists() {
        let existing_root = git_text(&worktree_dir, &["rev-parse", "--show-toplevel"])?;
        if !same_path(Path::new(&existing_root), &worktree_dir) {
            return Err(format!(
                "已有路径 {} 不是预期的任务 worktree",
                worktree_dir.display()
            ));
        }
        preflight(&worktree_dir, task_id)?;
        if !same_path(&common_dir(&worktree_dir)?, &common_dir(repo_root)?) {
            return Err("已有 worktree 不属于当前主仓".into());
        }
    } else {
        let root = worktree_dir
            .parent()
            .ok_or("任务 worktree 路径无效".to_string())?;
        std::fs::create_dir_all(root)
            .map_err(|error| format!("创建任务 worktree 根目录失败：{error}"))?;
        let local_ref = format!("refs/heads/{branch_name}");
        let exists = git(repo_root, &["show-ref", "--verify", "--quiet", &local_ref]).is_ok();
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
                start_point,
            ]
        };
        git(repo_root, &args)?;
        preflight(&worktree_dir, task_id)?;
    }
    Ok(worktree_dir)
}

fn common_dir(repo: &Path) -> Result<PathBuf, String> {
    canonical_common_dir(&git(repo, ABS_COMMON_DIR)?)
}

fn canonical_common_dir(bytes: &[u8]) -> Result<PathBuf, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "Git 输出不是 UTF-8".to_string())?;
    std::fs::canonicalize(text.trim()).map_err(|error| error.to_string())
}

fn cargo_target_dir(home: &Path, common: &Path) -> PathBuf {
    let hash = crate::sha256_hex(common.as_os_str().as_encoded_bytes());
    home.join(".rumi/runtime/cargo-target").join(hash)
}

pub(crate) fn llm_cargo_target(repo: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(value) = std::env::var_os("CARGO_TARGET_DIR") {
        return Ok(Some(value.into()));
    }
    // Non-repository conversations retain their original environment.
    let Ok(Some(common)) = linked_common_dir(repo) else {
        return Ok(None);
    };
    if !git_text(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .is_ok_and(|branch| branch.starts_with("task/"))
    {
        return Ok(None);
    }
    let home = std::env::var_os("HOME").ok_or("缺少 HOME，无法解析共享编译目录")?;
    let common = canonical_common_dir(&common)?;
    Ok(Some(cargo_target_dir(Path::new(&home), &common)))
}

/// 主仓与全部任务 worktree 共用的编译目录（与 llm_cargo_target 同一哈希），不要求当前在 task/ 分支。
pub(crate) fn shared_cargo_target(repo: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let common = common_dir(repo).ok()?;
    Some(cargo_target_dir(Path::new(&home), &common))
}

/// voice 引擎锚点：同一仓库的主 checkout 与全部 worktree 共用一个热执行器进程。
/// 返回（进程启动目录，池键身份）：仓库内锚定主 checkout，池键用规范化 common dir；
/// 不在仓库里或解析失败时回落原目录，保持原有按目录隔离的行为。
pub(crate) fn voice_engine_anchor(cwd: &Path) -> (PathBuf, PathBuf) {
    let Ok(common) = common_dir(cwd) else {
        return (cwd.to_path_buf(), cwd.to_path_buf());
    };
    let spawn = main_worktree_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    (spawn, common)
}

fn main_worktree_root(repo: &Path) -> Option<PathBuf> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let text = std::str::from_utf8(&out).ok()?;
    let mut lines = text.lines();
    let root = PathBuf::from(lines.next()?.strip_prefix("worktree ")?);
    // bare 仓库的首条 worktree 是 bare 目录本身，不能当工作目录。
    if lines.next() == Some("bare") {
        return None;
    }
    root.is_dir().then_some(root)
}

/// voice 引擎进程的编译目录。进程按仓库复用后环境变量只在首次启动钉死，
/// 同仓所有 linked worktree（不限 task/ 分支）必须解析到同一个共享目录。
pub(crate) fn engine_cargo_target(requested: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(value) = std::env::var_os("CARGO_TARGET_DIR") {
        return Ok(Some(value.into()));
    }
    if is_linked_worktree(requested).unwrap_or(false) {
        return Ok(shared_cargo_target(requested));
    }
    llm_cargo_target(requested)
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

#[derive(serde::Serialize, serde::Deserialize)]
struct ManagedWorktree {
    task: String,
    repo: PathBuf,
    path: PathBuf,
    data: PathBuf,
}

#[derive(Debug)]
struct WorktreeGuard(PathBuf);

/// 持锁者登记：撞锁时据此区分活锁与死进程残留锁。
#[derive(serde::Serialize, serde::Deserialize)]
struct LockHolder {
    pid: u32,
}

impl WorktreeGuard {
    fn acquire(repo: &Path) -> Result<Self, String> {
        let path = common_dir(repo)?.join("rumi-worktree-lock");
        Self::acquire_at(&path, Duration::from_secs(60), Duration::from_millis(250))
    }

    // 撞锁多是并发的建卡/清理短暂持锁：短间隔重试等它释放，总等待到上限仍撞锁才显式失败。
    // 非撞锁错误（权限、路径等）重试无意义，立即失败。活锁绝不自动移除；
    // 持锁进程已死的残留锁（重启/被杀时 Drop 没跑）立即接管，任务不被死锁卡住。
    fn acquire_at(path: &Path, timeout: Duration, interval: Duration) -> Result<Self, String> {
        let start = Instant::now();
        let mut next_stale_check = Instant::now();
        loop {
            match std::fs::create_dir(path) {
                Ok(()) => {
                    // 取锁后立即登记持锁者；登记失败就释放并报错，
                    // 保证活锁必有元数据，无元数据的锁才能按年龄兜底判残留。
                    let holder = LockHolder {
                        pid: std::process::id(),
                    };
                    let registered = serde_json::to_vec(&holder)
                        .ok()
                        .and_then(|raw| std::fs::write(path.join("holder.json"), raw).ok());
                    if registered.is_none() {
                        let _ = std::fs::remove_dir(path);
                        return Err("worktree 管理锁不可用：持锁者登记失败".into());
                    }
                    return Ok(Self(path.to_path_buf()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= next_stale_check {
                        next_stale_check = Instant::now() + Duration::from_secs(5);
                        if stale_lock(path) {
                            // 持锁者已死或遗留无主锁：接管重试；
                            // 两个等待者同时接管时由接下来的 mkdir 决出唯一胜者。
                            let _ = std::fs::remove_dir_all(path);
                            continue;
                        }
                    }
                    let waited = start.elapsed();
                    if waited >= timeout {
                        return Err(format!(
                            "worktree 管理锁不可用（不自动移除已有锁）：等待 {:.1}s 后仍被占用：{error}",
                            waited.as_secs_f64()
                        ));
                    }
                    std::thread::sleep(interval.min(timeout - waited));
                }
                Err(error) => {
                    return Err(format!(
                        "worktree 管理锁不可用（不自动移除已有锁）：{error}"
                    ));
                }
            }
        }
    }
}

/// 残留锁判定：有持锁者元数据按进程生死判；无元数据（旧版本锁，或持锁者
/// 登记前崩溃）按目录年龄兜底——新目录可能是活持锁者正在登记，宽限期内不动。
fn stale_lock(path: &Path) -> bool {
    stale_lock_with_grace(path, Duration::from_secs(30))
}

fn stale_lock_with_grace(path: &Path, grace: Duration) -> bool {
    if let Ok(raw) = std::fs::read(path.join("holder.json")) {
        if let Ok(holder) = serde_json::from_slice::<LockHolder>(&raw) {
            return !process_alive(holder.pid);
        }
    }
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > grace)
}

/// 进程探活：查不到就按活处理，绝不冒删活锁。PID 复用只会把死锁误判为活
/// （等到超时，不劣于旧行为），不会把活锁误判为死。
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

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("holder.json"));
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

pub(crate) fn registered_worktree_output(
    cwd: &Path,
    data: &Path,
    task: &str,
    relative: &Path,
) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    registered_worktree_output_from(cwd, exe_dir.as_deref(), data, task, relative)
}

fn registered_worktree_output_from(
    cwd: &Path,
    exe_dir: Option<&Path>,
    data: &Path,
    task: &str,
    relative: &Path,
) -> Option<PathBuf> {
    use std::path::Component;
    if relative != Path::new(".")
        && (relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_))))
    {
        return None;
    }
    // 读侧与写侧 prepare_local_task_worktree 用同一套回落：cwd 不在仓库时认可执行文件所在仓库。
    let resolved = repo_root_with_fallback(cwd, exe_dir).ok()?;
    let common = common_dir(&resolved).ok()?;
    let repo = common.parent()?;
    let expected = task_worktree_path(repo, task).ok()?;
    let record: ManagedWorktree = serde_json::from_slice(
        &std::fs::read(common.join("rumi-worktrees").join(format!("{task}.json"))).ok()?,
    )
    .ok()?;
    if record.task != task
        || record.repo != repo.canonicalize().ok()?
        || record.data != data.canonicalize().ok()?
        || record.path != expected
        || record.path.canonicalize().ok()? != record.path
        || common_dir(&record.path).ok()? != common
        || preflight(&record.path, task).is_err()
    {
        return None;
    }
    let output = record.path.join(relative).canonicalize().ok()?;
    output.starts_with(&record.path).then_some(output)
}

#[derive(Debug, PartialEq, Eq)]
enum ReclaimOutcome {
    Reclaimed,
    Skipped,
    Retained(String),
}

/// 卡收尾落成 done 后自动回收任务 worktree 与本地分支。
/// 只做内部日志记录：不阻塞收尾，也不发房间消息、不进巡检或回执正文。
pub(crate) fn reclaim_done_worktree(repo_hint: Option<&Path>, data: &Path, task_id: &str) {
    match reclaim_task_worktree_inner(repo_hint, data, task_id) {
        Ok(ReclaimOutcome::Reclaimed | ReclaimOutcome::Skipped) => {}
        Ok(ReclaimOutcome::Retained(message)) => {
            let _ = crate::log_err(data, &message);
        }
        Err(error) => {
            let _ = crate::log_err(data, &format!("worktree 自动回收失败 {task_id}：{error}"));
        }
    }
}

fn reclaim_task_worktree_inner(
    repo_hint: Option<&Path>,
    data: &Path,
    task_id: &str,
) -> Result<ReclaimOutcome, String> {
    let resolved = match repo_hint {
        Some(repo) => repo.to_path_buf(),
        None => {
            let Ok(cwd) = std::env::current_dir() else {
                return Ok(ReclaimOutcome::Skipped);
            };
            match resolve_repo_root(&cwd) {
                Ok(repo) => repo,
                Err(_) => return Ok(ReclaimOutcome::Skipped),
            }
        }
    };
    let common = common_dir(&resolved)?;
    let Some(repo) = common.parent() else {
        return Ok(ReclaimOutcome::Skipped);
    };
    let repo = std::fs::canonicalize(repo).map_err(|error| error.to_string())?;
    let record_path = common
        .join("rumi-worktrees")
        .join(format!("{task_id}.json"));
    let raw = match std::fs::read(&record_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReclaimOutcome::Skipped);
        }
        Err(error) => return Err(format!("登记不可读：{error}")),
    };
    let record: ManagedWorktree =
        serde_json::from_slice(&raw).map_err(|error| format!("登记损坏：{error}"))?;
    let data = std::fs::canonicalize(data).map_err(|error| error.to_string())?;
    let owned = record.task == task_id
        && same_path(&record.repo, &repo)
        && same_path(&record.data, &data)
        && task_worktree_path(&repo, task_id).is_ok_and(|path| same_path(&path, &record.path))
        && !same_path(&repo, &record.path);
    if !owned {
        return Err("登记路径或仓库归属不符".into());
    }
    if !record.path.exists() {
        return Err(format!("worktree 目录不存在：{}", record.path.display()));
    }
    preflight(&record.path, task_id)?;
    if !git(
        &record.path,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return Ok(ReclaimOutcome::Retained(format!(
            "worktree 自动回收保留 {task_id}：有未提交或未跟踪文件"
        )));
    }
    // 结案不等于已合并：分支提交未被本机 main 包含就整体保留（worktree、登记与分支都不动），
    // 只把原因记进保留回执，不再强删本地任务分支。
    let branch = task_branch(task_id);
    let branch_ref = format!("refs/heads/{branch}");
    let has_branch = git(&repo, &["show-ref", "--verify", "--quiet", &branch_ref]).is_ok();
    if has_branch && !branch_merged_into_main(&repo, &branch) {
        return Ok(ReclaimOutcome::Retained(format!(
            "worktree 自动回收保留 {task_id}：本地任务分支 {branch} 未确认合入本机 main，保留 worktree 与分支"
        )));
    }
    let _guard = WorktreeGuard::acquire_at(
        &common.join("rumi-worktree-lock"),
        Duration::ZERO,
        Duration::ZERO,
    )?;
    let path = record.path.to_str().ok_or("路径不是 UTF-8")?;
    git(&repo, &["worktree", "remove", path])?;
    if let Err(error) = std::fs::remove_file(&record_path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("登记删除失败：{error}"));
        }
    }
    if has_branch {
        git(&repo, &["branch", "-D", &branch])?;
    }
    Ok(ReclaimOutcome::Reclaimed)
}

/// 任务分支是否已确认合入本机 main：分支提示提交被 `refs/heads/main` 包含。
/// 本机没有 main 或 Git 查不动都按「未确认合入」处理——证据不足就保留，不强删。
fn branch_merged_into_main(repo: &Path, branch: &str) -> bool {
    let main_ref = "refs/heads/main";
    if git(repo, &["show-ref", "--verify", "--quiet", main_ref]).is_err() {
        return false;
    }
    git(
        repo,
        &[
            "merge-base",
            "--is-ancestor",
            &format!("refs/heads/{branch}"),
            main_ref,
        ],
    )
    .is_ok()
}

#[cfg(test)]
mod repo_root_tests {
    use super::*;

    #[test]
    fn repo_root_falls_back_to_executable_repo_only_outside_a_repo() {
        let root = std::env::temp_dir().join(format!(
            "rumi-repo-root-{}",
            rumi_core::protocol::nid()
        ));
        let outside = root.join("outside");
        let repo = root.join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();

        // cwd 不在仓库里：报错须带上 cwd 与 git 的真实原因。
        let error = repo_root_with_fallback(&outside, None).unwrap_err();
        assert!(error.contains(&outside.display().to_string()), "{error}");
        assert!(error.contains("not a git repository"), "{error}");

        // 可执行文件在仓库里时回落到该仓库。
        let resolved = repo_root_with_fallback(&outside, Some(&repo)).unwrap();
        assert_eq!(resolved, repo.canonicalize().unwrap());

        // cwd 本身在仓库里时不受可执行文件位置影响。
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-b", "main"]).unwrap();
        let resolved = repo_root_with_fallback(&other, Some(&repo)).unwrap();
        assert_eq!(resolved, other.canonicalize().unwrap());

        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn resolves_only_the_registered_worktree_output() {
        assert_registered_worktree_output("repo");
        #[cfg(unix)]
        assert_registered_worktree_output("repo\nwith newline");
    }

    fn assert_registered_worktree_output(repo_name: &str) {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-output-{}",
            rumi_core::protocol::nid()
        ));
        let repo = root.join(repo_name);
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir(&data).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        )
        .unwrap();
        let tree = prepare_local_task_worktree(&repo, "card-1", &data).unwrap();
        assert!(linked_common_dir(&repo).unwrap().is_none());
        let linked_common = linked_common_dir(&tree).unwrap().unwrap();
        assert_eq!(
            canonical_common_dir(&linked_common).unwrap(),
            common_dir(&repo).unwrap()
        );
        std::fs::write(repo.join("output.txt"), "unrelated primary output").unwrap();
        let locate = |data: &Path, card: &str, path: &str| {
            registered_worktree_output(&repo, data, card, Path::new(path))
        };
        assert_eq!(locate(&data, "card-1", "."), Some(tree.clone()));
        assert_eq!(locate(&data, "card-2", "."), None);
        assert_eq!(locate(&repo, "card-1", "."), None);
        assert_eq!(locate(&data, "card-1", ""), None);
        assert_eq!(locate(&data, "card-1", "output.txt"), None);
        let output = tree.join("output.txt");
        std::fs::write(&output, "current worktree delivery").unwrap();
        assert_eq!(locate(&data, "card-1", "output.txt"), Some(output));
        assert_eq!(locate(&data, "card-2", "output.txt"), None);
        assert_eq!(locate(&repo, "card-1", "output.txt"), None);
        assert_eq!(locate(&data, "card-1", "../output.txt"), None);
        // cwd 不在任何仓库时，与写侧一样回落到可执行文件所在仓库。
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        assert_eq!(
            registered_worktree_output_from(&outside, Some(&repo), &data, "card-1", Path::new(".")),
            Some(tree.clone())
        );
        assert_eq!(
            registered_worktree_output_from(&outside, None, &data, "card-1", Path::new(".")),
            None
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(repo.join("output.txt"), tree.join("outside.txt")).unwrap();
            assert_eq!(locate(&data, "card-1", "outside.txt"), None);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod worktree_guard_tests {
    use super::*;

    #[test]
    fn acquire_waits_for_release_instead_of_failing_on_collision() {
        let root =
            std::env::temp_dir().join(format!("rumi-worktree-lock-{}", rumi_core::protocol::nid()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        let lock = common_dir(&repo).unwrap().join("rumi-worktree-lock");
        std::fs::create_dir(&lock).unwrap();
        // 缺陷基线对照：旧实现只做一次 create_dir，撞锁立即得到 AlreadyExists 而失败。
        let baseline = std::fs::create_dir(&lock).unwrap_err();
        assert_eq!(baseline.kind(), std::io::ErrorKind::AlreadyExists);

        let releaser = {
            let lock = lock.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                std::fs::remove_dir(&lock).unwrap();
            })
        };
        let start = Instant::now();
        let guard = WorktreeGuard::acquire(&repo).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(300));
        releaser.join().unwrap();
        assert!(lock.exists());
        drop(guard);
        assert!(!lock.exists());
        // 锁释放后可再次取得。
        let guard = WorktreeGuard::acquire(&repo).unwrap();
        assert!(lock.exists());
        drop(guard);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn acquire_times_out_explicitly_and_keeps_existing_lock() {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-lock-timeout-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("rumi-worktree-lock");
        std::fs::create_dir(&lock).unwrap();
        let start = Instant::now();
        let error =
            WorktreeGuard::acquire_at(&lock, Duration::from_millis(200), Duration::from_millis(20))
                .unwrap_err();
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert!(error.contains("不自动移除已有锁"), "{error}");
        assert!(error.contains("仍被占用"), "{error}");
        // 负对照：超时也不移除他方持有的锁。
        assert!(lock.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn acquire_fails_fast_when_error_is_not_a_collision() {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-lock-fast-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("missing-parent").join("rumi-worktree-lock");
        let start = Instant::now();
        let error =
            WorktreeGuard::acquire_at(&lock, Duration::from_secs(10), Duration::from_millis(20))
                .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(error.contains("不自动移除已有锁"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 持锁进程已死的残留锁：立即接管，任务不被死锁卡满 60s。
    #[test]
    fn dead_holder_lock_is_taken_over_immediately() {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-lock-dead-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("rumi-worktree-lock");
        std::fs::create_dir(&lock).unwrap();
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sleep" })
            .args(if cfg!(windows) {
                vec!["/C", "ping -n 30 127.0.0.1 >NUL"]
            } else {
                vec!["30"]
            })
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::write(
            lock.join("holder.json"),
            serde_json::to_vec(&LockHolder { pid: dead_pid }).unwrap(),
        )
        .unwrap();
        let start = Instant::now();
        let guard =
            WorktreeGuard::acquire_at(&lock, Duration::from_secs(5), Duration::from_millis(20))
                .unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(lock.exists());
        drop(guard);
        assert!(!lock.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 活持锁者的锁绝不被接管：等到超时显式失败，锁原样保留。
    #[test]
    fn live_holder_lock_is_never_taken_over() {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-lock-live-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("rumi-worktree-lock");
        std::fs::create_dir(&lock).unwrap();
        std::fs::write(
            lock.join("holder.json"),
            serde_json::to_vec(&LockHolder {
                pid: std::process::id(),
            })
            .unwrap(),
        )
        .unwrap();
        let error =
            WorktreeGuard::acquire_at(&lock, Duration::from_millis(200), Duration::from_millis(20))
                .unwrap_err();
        assert!(error.contains("仍被占用"), "{error}");
        assert!(lock.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 无元数据的遗留锁按目录年龄兜底：宽限期内不动（可能是活持锁者正在登记），
    /// 超过宽限期判残留。
    #[test]
    fn legacy_empty_lock_respects_grace() {
        let root = std::env::temp_dir().join(format!(
            "rumi-worktree-lock-legacy-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("rumi-worktree-lock");
        std::fs::create_dir(&lock).unwrap();
        assert!(!stale_lock(&lock));
        assert!(!stale_lock_with_grace(&lock, Duration::from_secs(30)));
        assert!(stale_lock_with_grace(&lock, Duration::ZERO));
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn prune_reason(repo: &Path, record: &ManagedWorktree, active: &[PathBuf]) -> Result<(), String> {
    // 归属：新根 repo/.worktrees/<task>；旧根 ../<name>-worktrees/<task> 且目录仍在时也认，
    // 这样改路径前排下的旧登记还能被清掉，不用批量 git worktree move。
    let owned = same_path(&task_worktree_path(repo, &record.task)?, &record.path)
        || legacy_task_worktree_path(repo, &record.task)
            .is_some_and(|legacy| record.path.exists() && same_path(&legacy, &record.path));
    if !same_path(repo, &record.repo)
        || !owned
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
    // 只看真正的改动与未跟踪文件：target/ 等被忽略产物是编译副产物，
    // 带上 --ignored 会让任何编译过的 worktree 永远清不掉。
    if !git(
        &record.path,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return Err("有未提交或未跟踪文件".into());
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
        return Err(
            "落地只能在任务 worktree 内执行；主 checkout 只做 pull 与 build，不做 merge".into(),
        );
    }
    let branch = git_text(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if branch == "main" {
        return Err("落地须在任务分支上执行，不能在 main 上".into());
    }
    if !git(&root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err("工作区有未提交改动，先提交再落地".into());
    }
    git_fetch(&root, &["fetch", "origin", "--prune"])?;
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
    Ok(format!(
        "{branch} 已落地 origin/main：{head}，{ahead} 个提交"
    ))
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
        git_fetch(&repo, &["fetch", "--all", "--prune"])?;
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

#[cfg(test)]
mod fetch_retry_tests {
    use super::*;
    use std::cell::RefCell;

    // 与线上 cron 记录同形的真实报错（SSH 走代理隧道被掐断）。
    fn network_error() -> String {
        "仓库校验未通过：git fetch origin --prune（cwd=/repo）：Connection closed by 198.18.0.18 port 22".into()
    }

    fn auth_error() -> String {
        "仓库校验未通过：git fetch origin --prune（cwd=/repo）：Permission denied (publickey).".into()
    }

    #[test]
    fn transient_network_failure_retries_then_succeeds() {
        let calls = RefCell::new(0);
        let sleeps = RefCell::new(Vec::new());
        let result = fetch_with_retry(
            || {
                let mut calls = calls.borrow_mut();
                *calls += 1;
                if *calls < 3 {
                    Err(network_error())
                } else {
                    Ok(b"ok".to_vec())
                }
            },
            |delay| sleeps.borrow_mut().push(delay),
            FETCH_RETRY_DELAYS,
        );
        assert_eq!(result.unwrap(), b"ok");
        assert_eq!(*calls.borrow(), 3);
        // 间隔递增，且只等到成功为止。
        assert_eq!(
            *sleeps.borrow(),
            vec![Duration::from_secs(2), Duration::from_secs(5)]
        );
    }

    #[test]
    fn non_network_failure_fails_immediately_without_retry() {
        let calls = RefCell::new(0);
        let result = fetch_with_retry(
            || {
                *calls.borrow_mut() += 1;
                Err(auth_error())
            },
            |_| panic!("非网络错误不应等待重试"),
            FETCH_RETRY_DELAYS,
        );
        assert_eq!(result.unwrap_err(), auth_error());
        assert_eq!(*calls.borrow(), 1);
    }

    #[test]
    fn exhausted_retries_keep_original_format_and_report_count() {
        let calls = RefCell::new(0);
        let sleeps = RefCell::new(Vec::new());
        let result = fetch_with_retry(
            || {
                *calls.borrow_mut() += 1;
                Err(network_error())
            },
            |delay| sleeps.borrow_mut().push(delay),
            FETCH_RETRY_DELAYS,
        );
        let error = result.unwrap_err();
        // 首次 + 3 次重试；原报错格式保留，末尾追加已重试次数。
        assert_eq!(*calls.borrow(), 1 + FETCH_RETRY_DELAYS.len());
        assert_eq!(sleeps.borrow().len(), FETCH_RETRY_DELAYS.len());
        assert!(error.starts_with("仓库校验未通过：git fetch origin --prune（cwd=/repo）"));
        assert!(error.contains("Connection closed by 198.18.0.18 port 22"));
        assert!(error.ends_with("（已重试 3 次）"));
    }

    #[test]
    fn non_network_error_after_transient_retry_still_reports_count() {
        let calls = RefCell::new(0);
        let result = fetch_with_retry(
            || {
                let mut calls = calls.borrow_mut();
                *calls += 1;
                if *calls == 1 {
                    Err(network_error())
                } else {
                    Err(auth_error())
                }
            },
            |_| {},
            FETCH_RETRY_DELAYS,
        );
        let error = result.unwrap_err();
        assert_eq!(*calls.borrow(), 2);
        assert!(error.contains("Permission denied"));
        assert!(error.ends_with("（已重试 1 次）"));
    }

    #[test]
    fn classifier_separates_transient_network_from_fatal_errors() {
        for error in [
            "ssh: connect to host github.com port 22: Undefined error: 0",
            "Connection closed by 198.18.0.18 port 22",
            "ssh: connect to host github.com port 22: Connection timed out",
            "fatal: unable to access 'https://github.com/…': Could not resolve host: github.com",
            "fetch-pack: unexpected disconnect while reading sideband packet",
            "fatal: early EOF",
            "error: RPC failed; curl 56 OpenSSL SSL_read: Connection was reset",
            "ssh: connect to host github.com port 22: Connection refused",
        ] {
            assert!(is_transient_network_error(error), "应判为瞬时网络错误：{error}");
        }
        for error in [
            "Permission denied (publickey).",
            "fatal: Authentication failed for 'https://github.com/…'",
            "ERROR: Repository not found.",
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            "fatal: 'origin' does not appear to be a git repository",
            "fatal: couldn't find remote ref refs/heads/no-such-branch",
            "仓库校验无法执行 Git：No such file or directory",
        ] {
            assert!(!is_transient_network_error(error), "不应重试：{error}");
        }
    }
}

#[cfg(test)]
mod voice_anchor_tests {
    use super::*;

    fn fixture_repo(root: &Path, name: &str) -> PathBuf {
        let repo = root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        git(
            &repo,
            &[
                "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "fixture",
            ],
        )
        .unwrap();
        repo
    }

    #[test]
    fn anchor_pins_main_checkout_and_shared_identity_for_all_worktrees() {
        let root = std::env::temp_dir().join(format!(
            "rumi-voice-anchor-policy-{}",
            rumi_core::protocol::nid()
        ));
        let repo = fixture_repo(&root, "repo");
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let tree_a = prepare_local_task_worktree(&repo, "card-a", &data).unwrap();
        let tree_b = prepare_local_task_worktree(&repo, "card-b", &data).unwrap();

        let (spawn_a, id_a) = voice_engine_anchor(&tree_a);
        let (spawn_b, id_b) = voice_engine_anchor(&tree_b);
        let (spawn_main, id_main) = voice_engine_anchor(&repo);
        assert_eq!(id_a, id_b);
        assert_eq!(id_a, id_main);
        assert_eq!(spawn_a.canonicalize().unwrap(), repo.canonicalize().unwrap());
        assert_eq!(spawn_b.canonicalize().unwrap(), repo.canonicalize().unwrap());
        assert_eq!(spawn_main.canonicalize().unwrap(), repo.canonicalize().unwrap());

        // 同仓所有 linked worktree 的编译目录一致，且与主仓共享目录同哈希。
        let target_a = engine_cargo_target(&tree_a).unwrap();
        let target_b = engine_cargo_target(&tree_b).unwrap();
        assert_eq!(target_a, target_b);
        if std::env::var_os("CARGO_TARGET_DIR").is_none() {
            assert_eq!(target_a, shared_cargo_target(&repo));
        }

        // 非仓库目录回落原目录，不锚定、不共享。
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let (spawn_out, id_out) = voice_engine_anchor(&outside);
        assert_eq!(spawn_out, outside);
        assert_eq!(id_out, outside);
        assert_ne!(id_out, id_a);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn anchor_falls_back_to_cwd_for_bare_repo() {
        let root = std::env::temp_dir().join(format!(
            "rumi-voice-anchor-bare-{}",
            rumi_core::protocol::nid()
        ));
        let bare = root.join("bare.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
        let (spawn, identity) = voice_engine_anchor(&bare);
        assert_eq!(spawn, bare);
        assert_eq!(identity.canonicalize().unwrap(), bare.canonicalize().unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod agents_md_tests {
    use super::*;

    #[test]
    fn agents_md_reads_repo_root_for_repo_cards_only() {
        let root = std::env::temp_dir().join(format!("rumi-agents-repo-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-b", "main"]).unwrap();
        std::fs::write(root.join("AGENTS.md"), "# 仓库规矩\n改前先读。\n").unwrap();
        // 仓库子目录也读仓库根那份。
        let nested = root.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        let text = agents_md(&nested).expect("仓库卡应读到仓库根 AGENTS.md");
        assert!(text.contains("改前先读"), "{text}");

        // 仓库里没有该文件（或只有空白）：不注入。
        std::fs::remove_file(root.join("AGENTS.md")).unwrap();
        assert!(agents_md(&root).is_none());
        std::fs::write(root.join("AGENTS.md"), " \n\t\n").unwrap();
        assert!(agents_md(&root).is_none());

        // 不在任何代码仓库里的目录：不注入，不回落到可执行文件所在仓库。
        let outside = std::env::temp_dir().join(format!("rumi-agents-outside-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("AGENTS.md"), "不是仓库里的文件").unwrap();
        assert!(agents_md(&outside).is_none());

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}

/// `cwd` 所在 Git 工作树的根目录：`cwd` 本身不在任何仓库里时返回 None。
/// 与 `resolve_repo_root` 不同，这里不回落到可执行文件所在仓库。
fn worktree_root(cwd: &Path) -> Option<PathBuf> {
    let text = git_text(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    let root = text.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// `cwd` 所在仓库根目录的 `AGENTS.md` 正文：不在代码仓库里、或仓库根没有该文件（空文件也算没有）
/// 时返回 None。派单提示词用它在改仓库的卡里直接带原文；不回落到可执行文件所在仓库，
/// 不涉及代码仓库的卡就不注入。
pub(crate) fn agents_md(cwd: &Path) -> Option<String> {
    let root = worktree_root(cwd)?;
    let text = std::fs::read_to_string(root.join("AGENTS.md")).ok()?;
    (!text.trim().is_empty()).then_some(text)
}
