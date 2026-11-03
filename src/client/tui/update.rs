//! update responsibility extracted from the event loop.

use super::*;

const RUMI_BIN_NAME: &str = "rumi";

pub(super) fn spawn_update(notes: mpsc::UnboundedSender<Note>) {
    let Some(root) = workspace_root() else {
        let _ = notes.send(Note::Update(Err("找不到 Cargo.toml".into())));
        return;
    };
    let current_exe = std::env::current_exe().ok();
    let release = current_exe.as_ref().is_some_and(|p| {
        p.components().any(|c| c.as_os_str() == "release")
            && p.components().any(|c| c.as_os_str() == "target")
    });
    let build_binary = root
        .join("target")
        .join(if release { "release" } else { "debug" })
        .join(RUMI_BIN_NAME);
    tokio::spawn(async move {
        let mut cmd = tokio::process::Command::new("cargo");
        cmd.arg("build")
            .current_dir(&root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if release {
            cmd.arg("--release");
        }
        let msg = match cmd.output().await {
            Ok(out) if out.status.success() => {
                let current_exe = current_exe.ok_or_else(|| "无法解析当前 rumi 路径".to_string());
                match current_exe {
                    Ok(current_exe) => {
                        let path = std::env::var_os("PATH");
                        let name = std::env::args()
                            .next()
                            .and_then(|arg| {
                                std::path::PathBuf::from(arg).file_name().map(Into::into)
                            })
                            .unwrap_or_else(|| std::ffi::OsString::from(RUMI_BIN_NAME));
                        let target = resolve_install_target(
                            &current_exe,
                            path.as_deref(),
                            &name,
                            &build_binary,
                        )
                        .and_then(|target| install_binary(&build_binary, &target));
                        match target {
                            Ok(()) => Ok(()),
                            Err(e) => Err(format!("安装更新失败: {e}")),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            Ok(out) => Err(format!("编译失败: {}", tail_line(&out.stderr))),
            Err(e) => Err(format!("编译失败: {e}")),
        };
        let _ = notes.send(Note::Update(msg));
    });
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

fn is_executable_file(path: &std::path::Path) -> bool {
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

fn install_binary(source: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let source = std::fs::canonicalize(source).map_err(|e| format!("解析编译产物失败: {e}"))?;
    let target = std::fs::canonicalize(target).map_err(|e| format!("解析安装目标失败: {e}"))?;
    if source == target {
        return Ok(());
    }
    let target_meta =
        std::fs::metadata(&target).map_err(|e| format!("读取安装目标权限失败: {e}"))?;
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
        let mut input = std::fs::File::open(&source).map_err(|e| e.to_string())?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
        output
            .set_permissions(target_meta.permissions())
            .map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|e| format!("原子替换 {} 失败: {e}", target.display()))
}

pub(super) fn workspace_root() -> Option<std::path::PathBuf> {
    let mut starts = vec![copilot::cwd()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            starts.push(dir.to_path_buf());
        }
    }
    for start in starts {
        let mut dir = start;
        for _ in 0..8 {
            if dir.join("Cargo.toml").is_file() {
                return Some(dir);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    None
}

pub(super) fn tail_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("编译失败");
    let t = line.trim();
    t.chars().take(80).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn native_binary(path: &std::path::Path, marker: &[u8]) {
        std::fs::write(path, [b"\x7fELF".as_slice(), marker].concat()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn install_target_follows_path_symlink_to_binary() {
        let dir = scratch();
        let current = dir.join("current");
        let installed = dir.join("installed");
        let link = dir.join("bin").join("rumi");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        native_binary(&current, b"current");
        native_binary(&installed, b"installed");
        std::os::unix::fs::symlink(&installed, &link).unwrap();

        assert_eq!(
            resolve_install_target(
                &current,
                Some(link.parent().unwrap().as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &current,
            )
            .unwrap(),
            std::fs::canonicalize(&installed).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_target_uses_path_binary_and_current_build_binary() {
        let dir = scratch();
        let current = dir.join("current");
        let build = dir.join("build");
        let entry_dir = dir.join("bin");
        std::fs::create_dir_all(&entry_dir).unwrap();
        let entry = entry_dir.join("rumi");
        native_binary(&current, b"current");
        native_binary(&build, b"build");
        native_binary(&entry, b"path");

        assert_eq!(
            resolve_install_target(
                &current,
                Some(entry_dir.as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&entry).unwrap()
        );
        assert_eq!(
            resolve_install_target(
                &build,
                Some(std::ffi::OsStr::new("")),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&build).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrapper_path_keeps_running_build_target() {
        let dir = scratch();
        let current = dir.join("current");
        let build = dir.join("build");
        let wrapper_dir = dir.join("bin");
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        native_binary(&current, b"current");
        native_binary(&build, b"build");
        std::fs::write(
            wrapper_dir.join("rumi"),
            b"#!/bin/sh\nexec /workspace/target/release/rumi\n",
        )
        .unwrap();
        std::fs::set_permissions(
            wrapper_dir.join("rumi"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        assert_eq!(
            resolve_install_target(
                &build,
                Some(wrapper_dir.as_os_str()),
                std::ffi::OsStr::new("rumi"),
                &build,
            )
            .unwrap(),
            std::fs::canonicalize(&build).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_replaces_path_binary_with_compiled_binary() {
        let dir = scratch();
        let source = dir.join("build");
        let target = dir.join("installed");
        native_binary(&source, b"new");
        native_binary(&target, b"old");
        install_binary(&source, &target).unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            std::fs::read(&source).unwrap()
        );
        assert!(is_native_binary(&target));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
