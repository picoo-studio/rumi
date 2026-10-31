//! update responsibility extracted from the event loop.

use super::*;

pub(super) fn spawn_update(notes: mpsc::UnboundedSender<Note>) {
    let Some(root) = workspace_root() else {
        let _ = notes.send(Note::Update(Err("找不到 Cargo.toml".into())));
        return;
    };
    let release = std::env::current_exe().ok().is_some_and(|p| {
        p.components().any(|c| c.as_os_str() == "release")
            && p.components().any(|c| c.as_os_str() == "target")
    });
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
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(tail_line(&out.stderr)),
            Err(e) => Err(format!("编译失败: {e}")),
        };
        let _ = notes.send(Note::Update(msg));
    });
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
