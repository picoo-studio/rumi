//! Agent duty files and execution targets for one room.
//!
//! The duty body lives in `agents/{name}.md`; `agents/rumi.md` is rumi's own
//! duty. rumi is the executor. Peer agents are clients that joined with their
//! own copilot; they are listed only while connected.
//!
//! `online` — the client is here, process not confirmed yet.
//! `ready` — the process has answered. Assign / @name land on it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rumi_core::protocol::{is_rumi, valid_name, Backend, RUMI};

pub const ONLINE: &str = "online";
pub const READY: &str = "ready";

fn keep_name(name: &str) -> bool {
    name == RUMI || name == "rumi" || valid_name(name)
}

fn local_duty(dir: &Path, name: &str) -> Option<String> {
    if !keep_name(name) {
        return None;
    }
    let file = if name == RUMI { "rumi" } else { name };
    read_duty_file(&dir.join("agents").join(format!("{file}.md")))
}

/// Read the local duty first; restore a missing duty from the authoritative git
/// repo before routing a task. Pairing alone never restores files.
pub fn duty(dir: &Path, name: &str) -> Option<String> {
    if !keep_name(name) {
        return None;
    }
    if is_rumi(name) {
        // The entry file may already be present while a companion doc such as
        // `tool-graph.md` is missing; link before reading so relative references
        // in the duty body always resolve.
        if let Err(e) = crate::agent::init_agent(dir) {
            crate::log_err(dir, &format!("恢复 rumi agent 入口失败：{e}"));
        }
        return local_duty(dir, name);
    }
    if let Some(text) = local_duty(dir, name) {
        return Some(text);
    }
    let _ = sync_authority_duty(dir, name);
    local_duty(dir, name)
}

pub fn git_pull(path: &Path) -> Result<String, String> {
    let root = git_root(path)
        .ok_or_else(|| format!("当前目录没有可用的 git 权威源：{}", crate::short_path(path)))?;
    let has_upstream = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .arg("rev-parse")
        .arg("--abbrev-ref")
        .arg("--symbolic-full-name")
        .arg("@{u}")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !has_upstream {
        return Ok(format!("{}（本地 git，无上游拉取）", root.display()));
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .arg("pull")
        .arg("--ff-only")
        .output()
        .map_err(|e| format!("git pull 失败：{e}"))?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        let msg = text.trim();
        return Err(if msg.is_empty() {
            "git pull 失败".to_string()
        } else {
            format!("git pull 失败：{msg}")
        });
    }
    Ok(root.display().to_string())
}

pub fn git_publish(path: &Path, name: &str) -> Result<String, String> {
    let root = git_root(path)
        .ok_or_else(|| format!("当前目录没有可用的 git 权威源：{}", crate::short_path(path)))?;
    let file = if name == RUMI { "rumi" } else { name };
    let agent = root.join("agents").join(format!("{file}.md"));
    let slug = agent
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_string());
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .arg("add")
        .arg(&agent)
        .status()
        .map_err(|e| format!("git add 失败：{e}"))?;
    if !status.success() {
        return Err("git add 失败".to_string());
    }
    let message = format!("chore: publish agent {slug}");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .arg("commit")
        .arg("-m")
        .arg(&message)
        .output()
        .map_err(|e| format!("git commit 失败：{e}"))?;
    if output.status.success() {
        Ok(format!("已发布 {slug} 到 git"))
    } else {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if msg.contains("nothing to commit") {
            Ok(format!("{slug} 已是最新，不需要新提交"))
        } else {
            Err(if msg.is_empty() {
                "git commit 失败".to_string()
            } else {
                format!("git commit 失败：{msg}")
            })
        }
    }
}

fn read_duty_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn git_root(path: &Path) -> Option<PathBuf> {
    let mut cur = if path.as_os_str().is_empty() {
        std::env::current_dir().ok()?
    } else {
        path.to_path_buf()
    };
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

fn sync_authority_duty(dir: &Path, name: &str) -> Result<String, String> {
    let root = git_root(dir)
        .ok_or_else(|| format!("当前目录没有可用的 git 权威源：{}", crate::short_path(dir)))?;
    let file = if name == RUMI { "rumi" } else { name };
    let source = root.join("agents").join(format!("{file}.md"));
    if !source.exists() {
        return Err(format!(
            "git 权威源缺少 agent {name}：{}",
            crate::short_path(&source)
        ));
    }
    let _ = git_pull(&root).ok();
    let source = root.join("agents").join(format!("{file}.md"));
    if !source.exists() {
        return Err(format!("git pull 后仍缺少 agent {name}"));
    }
    let target = dir.join("agents").join(format!("{file}.md"));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 agents 目录失败：{e}"))?;
    }
    let bytes = std::fs::read(&source).map_err(|e| format!("读取权威 agent 失败：{e}"))?;
    let should_write = match std::fs::read(&target) {
        Ok(existing) => existing != bytes,
        Err(_) => true,
    };
    if should_write {
        std::fs::write(&target, bytes).map_err(|e| format!("写入本地 agent 失败：{e}"))?;
    }
    read_duty_file(&target).ok_or_else(|| format!("agent {name} 为空"))
}

/// `peer_agents` are clients that joined with a copilot. `online` is "this
/// client is connected".
pub fn classify(peer_agents: &HashSet<String>, online: impl Fn(&str) -> bool) -> Vec<Backend> {
    let mut names: Vec<&str> = peer_agents.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter(|name| online(name))
        .map(|name| Backend {
            name: name.to_string(),
            owner: name.to_string(),
            state: READY.to_string(),
        })
        .collect()
}

pub fn accepts(state: &str) -> bool {
    state == ONLINE || state == READY
}

/// Default Assign runner: lowest available load, then name for stable ties.
/// Explicit live names bypass load checks and retain scheduler queueing.
pub fn choose_runner(
    explicit: Option<&str>,
    names: &[String],
    reachable: impl Fn(&str) -> bool,
    load: impl Fn(&str) -> Option<usize>,
) -> Result<String, String> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if reachable(name) {
            return Ok(name.to_string());
        }
        return Err(offline_reason(name));
    }
    let mut live: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| reachable(n))
        .collect();
    live.sort_unstable();
    live.dedup();
    match live.as_slice() {
        [] => Err("没有在线 runner".into()),
        _ => live
            .iter()
            .filter_map(|name| load(name).map(|load| (load, *name)))
            .min()
            .map(|(_, name)| name.to_string())
            .ok_or_else(|| "没有可用 runner：槽位已满或资源冲突".into()),
    }
}

pub fn offline_reason(name: &str) -> String {
    format!("{name} 不在线")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        crate::test_util::scratch()
    }

    #[test]
    fn git_repo_can_publish_and_restore_agent_duty() {
        let repo = dir();
        let agents = repo.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let source = agents.join("coder.md");
        std::fs::write(&source, "修代码\n").unwrap();
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("init")
            .status()
            .unwrap();
        assert!(git.success());
        let config = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("config")
            .arg("user.name")
            .arg("test-user")
            .status()
            .unwrap();
        assert!(config.success());
        let mail = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("config")
            .arg("user.email")
            .arg("test@example.com")
            .status()
            .unwrap();
        assert!(mail.success());
        let commit = git_publish(&repo, "coder").unwrap();
        assert!(
            commit.contains("已发布") || commit.contains("已是最新"),
            "{commit}"
        );
        let data = repo.join("data");
        std::fs::create_dir_all(data.join("agents")).unwrap();
        assert!(!data.join("agents/coder.md").exists());
        assert_eq!(duty(&data, "coder").as_deref(), Some("修代码"));
        std::fs::remove_file(data.join("agents").join("coder.md")).unwrap();
        assert!(!data.join("agents/coder.md").exists());
        let restored = sync_authority_duty(&data, "coder").unwrap();
        assert_eq!(restored, "修代码");
        assert_eq!(duty(&data, "coder").as_deref(), Some("修代码"));
        std::fs::remove_dir_all(repo).unwrap();
    }
}
