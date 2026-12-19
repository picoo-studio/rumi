use std::fs::File;
use std::io;
use std::path::{Component, Path};

use rumi_core::protocol::ClientMsg;

#[cfg(unix)]
const MAX_BYTES: u64 = 16 * 1024 * 1024;
type Fingerprint = [u8; 32];

pub(super) struct ArtifactReceipt {
    root: File,
    target: String,
    event_target: String,
    baseline: Baseline,
    shell_succeeded: bool,
    write_recorded: bool,
}

enum Baseline {
    Workspace(Option<Fingerprint>),
    PrivateTempAbsent(String),
}

impl ArtifactReceipt {
    pub(super) async fn start(cwd: &Path, state: &serde_json::Value) -> Option<Self> {
        state["delivery_state"]["dispatch_id"]
            .as_str()
            .filter(|id| !id.is_empty())?;
        let target = state["dispatch"]["output"]["reference"].as_str()?;
        let target = target.to_owned();
        let root = cwd.to_path_buf();
        let snapshot = tokio::task::spawn_blocking(move || {
            let (root, target, event_target, baseline) =
                if let Some(relative) = workspace_target(&root, &target) {
                    let root = open_workspace(&root)?;
                    let before = fingerprint(&root, &relative)?;
                    (
                        root,
                        relative.clone(),
                        relative,
                        Baseline::Workspace(before),
                    )
                } else if let Some(temp) = private_temp_target(&std::env::temp_dir(), &target)? {
                    let (root, name, event_target) = temp;
                    if private_temp_file(&root, &name)?.is_some() {
                        return Ok(None);
                    }
                    (
                        root,
                        name,
                        event_target,
                        Baseline::PrivateTempAbsent(target),
                    )
                } else {
                    return Ok(None);
                };
            Ok(Some(Self {
                root,
                target,
                event_target,
                baseline,
                shell_succeeded: false,
                write_recorded: false,
            }))
        })
        .await;
        report_snapshot(snapshot, "读取产物基线").flatten()
    }

    pub(super) fn observe(&mut self, action: &str, target: &str, result: &str) {
        if !crate::ledger::task::tool_event_succeeded(result) {
            return;
        }
        self.shell_succeeded |= matches!(action, "执行" | "执行命令")
            || crate::ledger::task::raw_tool_is_shell(action);
        self.write_recorded |= (matches!(action, "写入文件" | "修改文件" | "修改")
            || crate::ledger::task::raw_tool_is_write(action))
            && (Path::new(target) == Path::new(&self.event_target)
                || (crate::ledger::task::raw_tool_is_write(action)
                    && same_artifact_path(target, &self.event_target))
                || matches!(&self.baseline, Baseline::PrivateTempAbsent(path) if path == target));
    }

    pub(super) async fn finish(self, job_id: &str) -> Option<ClientMsg> {
        if !self.shell_succeeded || self.write_recorded {
            return None;
        }
        let snapshot = tokio::task::spawn_blocking(move || {
            let changed = match self.baseline {
                Baseline::Workspace(before) => {
                    let after = fingerprint(&self.root, &self.target)?;
                    after.is_some() && after != before
                }
                Baseline::PrivateTempAbsent(path) => {
                    verify_private_temp_file(&self.root, &path, &self.target)?
                }
            };
            Ok(changed.then_some(self.event_target))
        })
        .await;
        let target = report_snapshot(snapshot, "核对产物写入").flatten()?;
        Some(ClientMsg::TaskEvent {
            job_id: job_id.into(),
            action: "写入文件".into(),
            target,
            result: "完成".into(),
        })
    }
}

/// 原始路径可能是绝对路径或只剩文件名：按路径分量后缀互为结尾也视为同一产物。
fn same_artifact_path(target: &str, expected: &str) -> bool {
    let (target, expected) = (Path::new(target), Path::new(expected));
    !target.as_os_str().is_empty()
        && !expected.as_os_str().is_empty()
        && (target.ends_with(expected) || expected.ends_with(target))
}

fn report_snapshot<T>(
    snapshot: Result<io::Result<T>, tokio::task::JoinError>,
    operation: &str,
) -> Option<T> {
    match snapshot {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            crate::log_err_here(&format!("{operation}失败：{error}"));
            None
        }
        Err(error) => {
            crate::log_err_here(&format!("{operation}执行失败：{error}"));
            None
        }
    }
}

fn workspace_target(cwd: &Path, target: &str) -> Option<String> {
    let path = Path::new(target);
    let relative = if path.is_absolute() {
        path.strip_prefix(cwd).ok()?
    } else {
        path
    };
    let name = relative.to_str()?;
    (!name.is_empty()
        && target.trim() == target
        && name.trim() == name
        && name.chars().count() <= 96
        && !name.starts_with('~')
        && !name.contains([':', '\\'])
        && !target.chars().any(char::is_control)
        && relative.file_name().is_some()
        && relative.components().all(|part| match part {
            Component::Normal(name) => name != ".git",
            Component::CurDir => true,
            _ => false,
        }))
    .then(|| name.to_owned())
}

#[cfg(unix)]
fn private_temp_target(temp: &Path, target: &str) -> io::Result<Option<(File, String, String)>> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let path = Path::new(target);
    if !path.is_absolute() {
        return Ok(None);
    }
    let canonical;
    let base = if path.starts_with(temp) {
        temp
    } else {
        canonical = temp.canonicalize()?;
        canonical.as_path()
    };
    let Some(relative) = workspace_target(base, target) else {
        return Ok(None);
    };
    let mut parts = Path::new(&relative).components();
    let (Some(Component::Normal(dir)), Some(Component::Normal(name)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let name = name
        .to_str()
        .ok_or_else(|| io::Error::other("无效的临时产物名"))?;
    let event_target = format!("TMPDIR/{relative}");
    if event_target.chars().count() > 96 {
        return Ok(None);
    }
    let temp = open_workspace(base)?;
    let root = File::from(openat(
        &temp,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = root.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Ok(None);
    }
    Ok(Some((root, name.to_owned(), event_target)))
}

#[cfg(unix)]
fn private_temp_file(root: &File, target: &str) -> io::Result<Option<bool>> {
    use rustix::fs::{statat, AtFlags, FileType};
    use rustix::io::Errno;

    match statat(root, target, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_uid == rustix::process::geteuid().as_raw()
                && stat.st_nlink == 1,
        )),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn verify_private_temp_file(root: &File, path: &str, target: &str) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let Some((current, _, _)) = private_temp_target(&std::env::temp_dir(), path)? else {
        return Ok(false);
    };
    let (before, after) = (root.metadata()?, current.metadata()?);
    Ok(before.dev() == after.dev()
        && before.ino() == after.ino()
        && private_temp_file(root, target)? == Some(true))
}

#[cfg(not(unix))]
fn private_temp_target(_: &Path, _: &str) -> io::Result<Option<(File, String, String)>> {
    Ok(None)
}

#[cfg(not(unix))]
fn private_temp_file(_: &File, _: &str) -> io::Result<Option<bool>> {
    Ok(None)
}

#[cfg(not(unix))]
fn verify_private_temp_file(_: &File, _: &str, _: &str) -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
fn open_workspace(root: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    let fd = open(
        root.canonicalize()?,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

#[cfg(unix)]
fn fingerprint(root: &File, target: &str) -> io::Result<Option<Fingerprint>> {
    use rustix::fs::{openat, Mode, OFlags};
    use rustix::io::Errno;
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = root.try_clone()?;
    let target = Path::new(target);
    for part in target.parent().into_iter().flat_map(Path::components) {
        if let Component::Normal(name) = part {
            dir = match openat(&dir, name, flags | OFlags::DIRECTORY, Mode::empty()) {
                Ok(dir) => File::from(dir),
                Err(Errno::NOENT) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
        }
    }
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::other("缺少产物文件名"))?;
    let fd = match openat(&dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(io::Error::other("仅核对不超过 16 MiB 的普通文件"));
    }
    let mut hasher = Sha256::new();
    let mut limited = (&file).take(MAX_BYTES + 1);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_BYTES {
            return Err(io::Error::other("核对时产物超过 16 MiB"));
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(hasher.finalize().into()))
}

#[cfg(not(unix))]
fn open_workspace(_: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "当前平台不支持安全的产物回读",
    ))
}

#[cfg(not(unix))]
fn fingerprint(_: &File, _: &str) -> io::Result<Option<Fingerprint>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ledger::task::{record_tool_event, turn_receipt_status, unsupported_completion};
    use serde_json::json;
    use std::path::PathBuf;

    fn scratch() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rumi-artifact-{}-{}",
            std::process::id(),
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    fn state(target: &str) -> serde_json::Value {
        json!({
            "delivery_state": {"dispatch_id": "dispatch-1"},
            "dispatch": {"output": {"reference": target}},
        })
    }

    #[tokio::test]
    async fn changed_script_artifact_satisfies_current_job_write_gate() {
        let root = scratch();
        let target = "tmp/report.md";
        let job = "job-1";
        let absolute = root.join(target);
        let mut receipt = ArtifactReceipt::start(&root, &state(absolute.to_str().unwrap()))
            .await
            .unwrap();
        let status = std::process::Command::new("sh")
            .args(["-c", "mkdir tmp && printf '%s' report > tmp/report.md"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        record_tool_event(&root, job, "执行", "命令", "完成", "workerone").unwrap();
        receipt.observe("执行", "命令", "完成");
        assert_eq!(unsupported_completion(&root, job, "已写入报告"), None);
        assert_eq!(
            turn_receipt_status(&root, job),
            "本轮回执：执行"
        );

        let Some(ClientMsg::TaskEvent {
            job_id,
            action,
            target: observed,
            result,
        }) = receipt.finish(job).await
        else {
            panic!("写入应产生本轮产物回执");
        };
        assert_eq!(observed, target);
        assert_eq!(job_id, job);
        record_tool_event(&root, &job_id, &action, &observed, &result, "workerone").unwrap();
        assert_eq!(unsupported_completion(&root, job, "已写入报告"), None);
        assert_eq!(unsupported_completion(&root, "other-job", "已写入报告"), None);
        assert_eq!(
            turn_receipt_status(&root, "other-job"),
            "未核实：本轮无成功工具回执"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn unchanged_artifact_failed_shell_and_existing_write_do_not_emit_receipts() {
        let root = scratch();
        let path = root.join("report.md");
        std::fs::write(&path, "original").unwrap();
        let state = state("report.md");
        let mut unchanged = ArtifactReceipt::start(&root, &state).await.unwrap();
        unchanged.observe("执行", "命令", "完成");
        std::fs::write(root.join("other.md"), "different artifact").unwrap();
        assert!(unchanged.finish("job-1").await.is_none());

        let mut failed = ArtifactReceipt::start(&root, &state).await.unwrap();
        failed.observe("执行", "命令", "失败（1ms）");
        std::fs::write(&path, "changed").unwrap();
        assert!(failed.finish("job-1").await.is_none());

        let mut modified = ArtifactReceipt::start(&root, &state).await.unwrap();
        modified.observe("执行命令", "命令", "完成（1ms）");
        std::fs::write(&path, "updated").unwrap();
        assert!(modified.finish("job-1").await.is_some());

        let mut existing = ArtifactReceipt::start(&root, &state).await.unwrap();
        existing.observe("执行命令", "命令", "完成（1ms）");
        existing.observe("修改文件", "report.md", "完成");
        std::fs::write(&path, "changed again").unwrap();
        assert!(existing.finish("job-1").await.is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn private_temp_receipt_accepts_only_new_regular_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let workspace = scratch();
        let private = scratch();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = private.join("chrome.txt");
        let dispatch = state(path.to_str().unwrap());
        let mut created = ArtifactReceipt::start(&workspace, &dispatch).await.unwrap();
        let status = std::process::Command::new("sh")
            .args(["-c", "printf '%s\\n' fixture-dom-content > \"$1\"", "sh"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        created.observe("执行命令", "命令", "完成（2ms）");
        let Some(ClientMsg::TaskEvent {
            job_id,
            action,
            target,
            result,
        }) = created.finish("chrome-job").await
        else {
            panic!("Chrome 的私有临时文件缺少写入回执");
        };
        assert!(target.starts_with("TMPDIR/") && target.ends_with("/chrome.txt"));
        record_tool_event(
            &workspace,
            &job_id,
            &action,
            &target,
            &result,
            "asset-script",
        )
        .unwrap();
        assert_eq!(
            unsupported_completion(&workspace, &job_id, "已写入 Chrome 结果"),
            None
        );
        assert!(ArtifactReceipt::start(&workspace, &dispatch)
            .await
            .is_none());

        std::fs::remove_file(&path).unwrap();
        let mut linked = ArtifactReceipt::start(&workspace, &dispatch).await.unwrap();
        linked.observe("执行命令", "命令", "完成");
        symlink(workspace.join("not-the-artifact"), &path).unwrap();
        assert!(linked.finish("chrome-job").await.is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ArtifactReceipt::start(&workspace, &dispatch)
            .await
            .is_none());
        std::fs::remove_dir_all(&private).unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[tokio::test]
    async fn snapshots_refuse_non_workspace_files_and_new_symlinks() {
        use std::os::unix::fs::symlink;

        let root = scratch();
        let outside = scratch();
        std::fs::write(outside.join("report.md"), "outside").unwrap();
        for target in [
            "../report.md",
            "~/report.md",
            "https://example.test/a",
            ".git/config",
            outside.join("report.md").to_str().unwrap(),
        ] {
            assert!(ArtifactReceipt::start(&root, &state(target))
                .await
                .is_none());
        }
        let mut receipt = ArtifactReceipt::start(&root, &state("tmp/report.md"))
            .await
            .unwrap();
        receipt.observe("执行", "命令", "完成");
        symlink(&outside, root.join("tmp")).unwrap();
        assert!(ArtifactReceipt::start(&root, &state("tmp/report.md"))
            .await
            .is_none());
        assert!(receipt.finish("job-1").await.is_none());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
