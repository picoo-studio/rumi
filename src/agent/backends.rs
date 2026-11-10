//! Named copilot backends for one room.
//!
//! `agents.json` is the mount table (name → owner, plus an optional working
//! directory and context-file path). It survives disconnect and hub restart.
//! Process liveness is not stored: the owner reports it with `ClientMsg::Ready`,
//! and it drops when that client leaves. The context file body is never stored
//! or written into the room; only the path is.
//!
//! A name counts as an agent only when that row and `agents/{name}.md` both
//! exist. The markdown body is the duty. Missing either side is not that agent.
//! The json row stays; this does not change what the mount table stores.
//!
//! `mounted` — saved, owner away. Assign / @name will not run.
//! `online` — owner is here, process not confirmed yet (or it has exited).
//! Work still routes to that machine; the process is started on demand.
//! `ready` — the copilot process has answered. Assign / @name land on it.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::protocol::{is_rumi, valid_name, Backend, RUMI};

pub const MOUNTED: &str = "mounted";
pub const ONLINE: &str = "online";
pub const READY: &str = "ready";

pub const AGENT_USAGE: &str = "用法 /agent 名字 [--cwd 目录] [--context 文件]，卸下用 /agent -名字";

/// How much of a role file is read. The model sees at most [`crate::agent::prompt::ROLE_CHARS`].
const CONTEXT_BYTES: u64 = 64 * 1024;

/// One saved mount. `cwd` and `context` empty means "not set".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mount {
    pub owner: String,
    pub cwd: String,
    pub context: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentCmd {
    List,
    Unmount {
        name: String,
    },
    Mount {
        name: String,
        cwd: Option<String>,
        context: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct MountRow {
    name: String,
    owner: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cwd: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    context: String,
}

pub fn load(dir: &Path) -> HashMap<String, Mount> {
    let path = dir.join("agents.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    if text.trim().is_empty() {
        return HashMap::new();
    }
    let rows: Vec<MountRow> = match serde_json::from_str(&text) {
        Ok(rows) => rows,
        Err(_) => {
            let _ = std::fs::rename(&path, dir.join("agents.json.bak"));
            return HashMap::new();
        }
    };
    let mut out = HashMap::new();
    for row in rows {
        if !keep_name(&row.name) || !valid_name(&row.owner) {
            continue;
        }
        let name = if row.name == "rumi" {
            RUMI.to_string()
        } else {
            row.name
        };
        out.entry(name).or_insert(Mount {
            owner: row.owner,
            cwd: row.cwd,
            context: row.context,
        });
    }
    out
}

pub fn save(dir: &Path, mounts: &HashMap<String, Mount>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut rows: Vec<MountRow> = mounts
        .iter()
        .map(|(name, mount)| MountRow {
            name: name.clone(),
            owner: mount.owner.clone(),
            cwd: mount.cwd.clone(),
            context: mount.context.clone(),
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let Ok(bytes) = serde_json::to_vec(&rows) else {
        return;
    };
    let path = dir.join("agents.json");
    let tmp = dir.join("agents.json.tmp");
    if std::fs::write(&tmp, &bytes).is_err() {
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::write(&path, bytes);
    }
}

/// `None` leaves the stored path. Returns whether anything changed.
pub fn merge_place(mount: &mut Mount, cwd: Option<String>, context: Option<String>) -> bool {
    let mut changed = false;
    if let Some(cwd) = cwd {
        if mount.cwd != cwd {
            mount.cwd = cwd;
            changed = true;
        }
    }
    if let Some(context) = context {
        if mount.context != context {
            mount.context = context;
            changed = true;
        }
    }
    changed
}

/// Room line for a mount. Paths only; this does not read the context file.
pub fn mounted_note(who: &str, name: &str, mount: &Mount, fresh: bool) -> String {
    let verb = if fresh { "挂上" } else { "更新" };
    let detail = place_detail(mount);
    if detail.is_empty() {
        format!("{who} {verb} {name}")
    } else {
        format!("{who} {verb} {name}（{detail}）")
    }
}

fn place_detail(mount: &Mount) -> String {
    let mut parts = Vec::new();
    if !mount.cwd.is_empty() {
        parts.push(crate::short_path(Path::new(&mount.cwd)));
    }
    if !mount.context.is_empty() {
        parts.push(format!(
            "上下文 {}",
            crate::short_path(Path::new(&mount.context))
        ));
    }
    parts.join("，")
}

/// Parse `/agent` arguments. Paths are not checked here.
pub fn parse_agent(arg: &str) -> Result<AgentCmd, String> {
    let tokens = split_words(arg)?;
    if tokens.is_empty() {
        return Ok(AgentCmd::List);
    }
    let head = &tokens[0];
    if let Some(name) = head.strip_prefix('-') {
        if name.is_empty() || tokens.len() != 1 || !keep_name(name) || is_rumi(name) {
            return Err("用法 /agent -名字".into());
        }
        return Ok(AgentCmd::Unmount {
            name: name.to_string(),
        });
    }
    if !keep_name(head) || is_rumi(head) {
        return Err(AGENT_USAGE.into());
    }
    let mut cwd = None;
    let mut context = None;
    let mut i = 1;
    while i < tokens.len() {
        let flag = tokens[i].as_str();
        let value = tokens.get(i + 1).map(String::as_str);
        match flag {
            "--cwd" => {
                let Some(value) = value.filter(|v| !v.starts_with("--")) else {
                    return Err("缺少 --cwd 的目录".into());
                };
                if cwd.is_some() {
                    return Err("重复的 --cwd".into());
                }
                cwd = Some(value.to_string());
                i += 2;
            }
            "--context" => {
                let Some(value) = value.filter(|v| !v.starts_with("--")) else {
                    return Err("缺少 --context 的文件".into());
                };
                if context.is_some() {
                    return Err("重复的 --context".into());
                }
                context = Some(value.to_string());
                i += 2;
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    Ok(AgentCmd::Mount {
        name: head.clone(),
        cwd,
        context,
    })
}

/// Expand `~`, then require a directory and/or a file. Returns canonical paths.
/// `None` stays `None`. Errors name the path and never include file contents.
pub fn check_paths(
    cwd: Option<&str>,
    context: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let cwd = match cwd {
        Some(raw) => Some(check_dir(raw)?),
        None => None,
    };
    let context = match context {
        Some(raw) => Some(check_file(raw)?),
        None => None,
    };
    Ok((cwd, context))
}

fn check_dir(raw: &str) -> Result<String, String> {
    let path = expand_tilde(raw)?;
    let shown = shown_place(&path, current_home().as_deref());
    let meta = std::fs::metadata(&path).map_err(|_| missing_place_error("工作目录", &shown))?;
    if !meta.is_dir() {
        return Err(format!("工作目录不是文件夹：{shown}"));
    }
    let canon =
        std::fs::canonicalize(&path).map_err(|_| missing_place_error("工作目录", &shown))?;
    Ok(shown_place(&canon, current_home().as_deref()))
}

fn check_file(raw: &str) -> Result<String, String> {
    let path = expand_tilde(raw)?;
    let shown = shown_place(&path, current_home().as_deref());
    let meta = std::fs::metadata(&path).map_err(|_| missing_place_error("上下文文件", &shown))?;
    if !meta.is_file() {
        return Err(format!("上下文不是文件：{shown}"));
    }
    let canon =
        std::fs::canonicalize(&path).map_err(|_| missing_place_error("上下文文件", &shown))?;
    Ok(shown_place(&canon, current_home().as_deref()))
}

pub fn resolve_place_dir(raw: &str) -> Result<PathBuf, String> {
    resolve_place_dir_with_home(raw, current_home().as_deref())
}

fn resolve_place_dir_with_home(raw: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let path = expand_tilde_with_home(raw, home)?;
    let shown = shown_place(&path, home);
    let meta = std::fs::metadata(&path).map_err(|_| missing_place_error("工作目录", &shown))?;
    if !meta.is_dir() {
        return Err(format!("工作目录不是文件夹：{shown}"));
    }
    std::fs::canonicalize(&path).map_err(|_| missing_place_error("工作目录", &shown))
}

pub fn resolve_place_file(raw: &str) -> Result<PathBuf, String> {
    resolve_place_file_with_home(raw, current_home().as_deref())
}

fn resolve_place_file_with_home(raw: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let path = expand_tilde_with_home(raw, home)?;
    let shown = shown_place(&path, home);
    let meta = std::fs::metadata(&path).map_err(|_| missing_place_error("上下文文件", &shown))?;
    if !meta.is_file() {
        return Err(format!("上下文不是文件：{shown}"));
    }
    std::fs::canonicalize(&path).map_err(|_| missing_place_error("上下文文件", &shown))
}

pub fn expand_tilde(raw: &str) -> Result<PathBuf, String> {
    expand_tilde_with_home(raw, current_home().as_deref())
}

fn expand_tilde_with_home(raw: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("路径是空的".into());
    }
    if raw == "~" || raw.starts_with("~/") {
        let Some(home) = home else {
            return Err("无法展开 ~".into());
        };
        let home = home.to_path_buf();
        if raw == "~" {
            return Ok(home);
        }
        return Ok(home.join(&raw[2..]));
    }
    Ok(PathBuf::from(raw))
}

/// Role text for one session. The error names the path, not the file body.
pub fn read_context(path: &str) -> Result<String, String> {
    let resolved = resolve_place_file(path)?;
    let label = shown_place(&resolved, current_home().as_deref());
    let file = std::fs::File::open(&resolved).map_err(|_| format!("上下文读不了：{label}"))?;
    let mut limited = file.take(CONTEXT_BYTES);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|_| format!("上下文读不了：{label}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn current_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn shown_place(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Some(text) = tilde_path(path, home) {
            return text;
        }
        if let Ok(canon_home) = std::fs::canonicalize(home) {
            if let Some(text) = tilde_path(path, &canon_home) {
                return text;
            }
        }
    }
    path.display().to_string()
}

fn tilde_path(path: &Path, home: &Path) -> Option<String> {
    let rest = path.strip_prefix(home).ok()?;
    Some(if rest.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", rest.display())
    })
}

fn missing_place_error(kind: &str, shown: &str) -> String {
    format!(
        "{kind}不存在：{shown}。请在执行设备上确认路径；若这是其他设备的绝对路径，请改用 ~/... 重新挂载"
    )
}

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

/// Mount rows that already have a local duty file. This check is read-only.
pub fn paired(dir: &Path, mounts: &HashMap<String, Mount>) -> HashMap<String, Mount> {
    mounts
        .iter()
        .filter(|(name, _)| local_duty(dir, name).is_some())
        .map(|(name, mount)| (name.clone(), mount.clone()))
        .collect()
}

fn split_words(arg: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in arg.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if quoted {
        return Err("引号没有成对".into());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// `peer_agents` are clients that joined with a copilot. `online` is "this
/// client is connected". `voice_ready` is mount names whose process answered.
pub fn classify(
    mounts: &HashMap<String, Mount>,
    peer_agents: &HashSet<String>,
    online: impl Fn(&str) -> bool,
    voice_ready: &HashSet<String>,
) -> Vec<Backend> {
    let mut rows = Vec::new();
    let mut names: Vec<&str> = mounts.keys().map(String::as_str).collect();
    names.extend(peer_agents.iter().map(String::as_str));
    names.sort_unstable();
    names.dedup();
    for name in names {
        if let Some(mount) = mounts.get(name) {
            let state = if !online(&mount.owner) {
                MOUNTED
            } else if voice_ready.contains(name) {
                READY
            } else {
                ONLINE
            };
            rows.push(Backend {
                name: name.to_string(),
                owner: mount.owner.clone(),
                state: state.to_string(),
                cwd: mount.cwd.clone(),
                context: mount.context.clone(),
            });
            continue;
        }
        if online(name) {
            rows.push(Backend {
                name: name.to_string(),
                owner: name.to_string(),
                state: READY.to_string(),
                cwd: String::new(),
                context: String::new(),
            });
        }
    }
    rows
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
    mounted: impl Fn(&str) -> bool,
    load: impl Fn(&str) -> Option<usize>,
) -> Result<String, String> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if reachable(name) {
            return Ok(name.to_string());
        }
        return Err(offline_reason(name, mounted(name)));
    }
    let mut live: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| reachable(n))
        .collect();
    live.sort_unstable();
    live.dedup();
    match live.as_slice() {
        [] => {
            let mut away: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|n| mounted(n))
                .collect();
            away.sort_unstable();
            away.dedup();
            match away.as_slice() {
                [] => Err("没有在线 runner".into()),
                [one] => Err(offline_reason(one, true)),
                many => Err(format!("已挂的 agent 主人都不在: {}", many.join(", "))),
            }
        }
        _ => live
            .iter()
            .filter_map(|name| load(name).map(|load| (load, *name)))
            .min()
            .map(|(_, name)| name.to_string())
            .ok_or_else(|| "没有可用 runner：槽位已满或资源冲突".into()),
    }
}

pub fn offline_reason(name: &str, mounted: bool) -> String {
    if mounted {
        format!("{name} 已挂，主人不在")
    } else {
        format!("{name} 不在线")
    }
}

/// One line for `/agent`. `me` is the local user; their mounts omit the owner.
pub fn summary(rows: &[Backend], me: &str) -> String {
    if rows.is_empty() {
        return "还没挂 agent。/agent 名字 挂上，/agent -名字 卸下".into();
    }
    let mut rows = rows.to_vec();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let parts: Vec<String> = rows
        .iter()
        .map(|row| {
            let label = match row.state.as_str() {
                READY => "就绪",
                ONLINE => "在线",
                MOUNTED => "已挂",
                other => other,
            };
            let mut text = if !row.owner.is_empty() && row.owner != me && row.owner != row.name {
                format!("{} {label}（{}）", row.name, row.owner)
            } else {
                format!("{} {label}", row.name)
            };
            if !row.cwd.is_empty() {
                text.push(' ');
                text.push_str(&crate::short_path(Path::new(&row.cwd)));
            }
            if !row.context.is_empty() {
                text.push_str(" 有上下文");
            }
            text
        })
        .collect();
    parts.join("，")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(owner: &str) -> Mount {
        Mount {
            owner: owner.into(),
            ..Mount::default()
        }
    }

    fn dir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rumi-agents-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn load_skips_bad_rows_and_keeps_the_first_name() {
        let dir = dir();
        std::fs::write(
            dir.join("agents.json"),
            r#"[
                {"name":"coder","owner":"alice"},
                {"name":"coder","owner":"bob"},
                {"name":"copilot","owner":"alice"},
                {"name":"rumi","owner":"alice"},
                {"name":"no pe","owner":"alice"},
                {"name":"scribe","owner":""}
            ]"#,
        )
        .unwrap();
        let mounts = load(&dir);
        assert_eq!(mounts.get("coder").map(|m| m.owner.as_str()), Some("alice"));
        assert!(mounts["coder"].cwd.is_empty());
        assert!(mounts["coder"].context.is_empty());
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[RUMI].owner, "alice");
        assert!(!mounts.contains_key("rumi"));
        save(&dir, &mounts);
        assert_eq!(load(&dir), mounts);
        assert!(paired(&dir, &mounts).is_empty());
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::write(dir.join("agents").join("coder.md"), "  修代码\n").unwrap();
        std::fs::write(dir.join("agents").join("stray.md"), "没在清单里\n").unwrap();
        std::fs::write(dir.join("agents").join("scribe.md"), "   \n").unwrap();
        let live = paired(&dir, &mounts);
        assert_eq!(live.len(), 1);
        assert_eq!(live.get("coder").map(|m| m.owner.as_str()), Some("alice"));
        assert_eq!(duty(&dir, "coder").as_deref(), Some("修代码"));
        assert!(duty(&dir, "stray").is_some());
        assert!(duty(&dir, "scribe").is_none());
        assert!(!live.contains_key("stray"));
    }

    #[test]
    fn corrupt_agents_json_is_renamed_aside() {
        let dir = dir();
        std::fs::write(dir.join("agents.json"), b"{not-json").unwrap();
        assert!(load(&dir).is_empty());
        assert!(dir.join("agents.json.bak").is_file());
        assert!(!dir.join("agents.json").exists());
    }

    #[test]
    fn save_roundtrip_is_sorted() {
        let dir = dir();
        let mut mounts = HashMap::new();
        mounts.insert("scribe".into(), seat("alice"));
        mounts.insert("coder".into(), seat("alice"));
        save(&dir, &mounts);
        let text = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(text.find("coder") < text.find("scribe"), "{text}");
        assert!(!dir.join("agents.json.tmp").exists());
        assert_eq!(load(&dir), mounts);
    }

    #[test]
    fn classify_splits_mounted_online_ready() {
        let mut mounts = HashMap::new();
        mounts.insert("coder".into(), seat("alice"));
        mounts.insert("vision".into(), seat("bob"));
        let mut peers = HashSet::new();
        peers.insert("ada".into());
        let mut ready = HashSet::new();
        ready.insert("coder".into());
        let online = |name: &str| name == "alice" || name == "ada";
        let rows = classify(&mounts, &peers, online, &ready);
        let state = |name: &str| {
            rows.iter()
                .find(|r| r.name == name)
                .map(|r| r.state.as_str())
                .unwrap()
        };
        assert_eq!(state("coder"), READY);
        assert_eq!(state("vision"), MOUNTED);
        assert_eq!(state("ada"), READY);
        assert!(rows.iter().all(|r| r.name != "bob"));
    }

    #[test]
    fn choose_runner_skips_away_mounts() {
        let names = vec!["ada".into(), "coder".into(), "vision".into()];
        let reachable = |n: &str| n == "ada";
        let mounted = |n: &str| n == "coder" || n == "vision";
        assert_eq!(
            choose_runner(None, &names, reachable, mounted, |_| Some(0)).unwrap(),
            "ada"
        );
        assert_eq!(
            choose_runner(Some("coder"), &names, reachable, mounted, |_| Some(0)).unwrap_err(),
            "coder 已挂，主人不在"
        );
        assert_eq!(
            choose_runner(Some("ghost"), &names, reachable, mounted, |_| Some(0)).unwrap_err(),
            "ghost 不在线"
        );
        assert_eq!(
            choose_runner(
                Some("bob"),
                &names,
                |n| n == "bob" || n == "ada",
                mounted,
                |_| None
            )
            .unwrap(),
            "bob",
            "在线的聊天客户端仍可被点名"
        );
        let away = vec!["coder".into(), "vision".into()];
        let err = choose_runner(None, &away, |_| false, mounted, |_| Some(0)).unwrap_err();
        assert_eq!(err, "已挂的 agent 主人都不在: coder, vision");
        assert_eq!(
            choose_runner(None, &["coder".into()], |_| false, mounted, |_| Some(0)).unwrap_err(),
            "coder 已挂，主人不在"
        );
        assert_eq!(
            choose_runner(None, &[], |_| false, |_| false, |_| Some(0)).unwrap_err(),
            "没有在线 runner"
        );
    }

    #[test]
    fn choose_runner_prefers_available_lowest_load_and_keeps_explicit() {
        let names = vec!["fiction-amber".into(), "fiction-violet".into()];
        let choose = |explicit, load| choose_runner(explicit, &names, |_| true, |_| false, load);
        let load: fn(&str) -> Option<usize> = |name| Some(usize::from(name == "fiction-amber"));
        assert_eq!(choose(None, load).unwrap(), "fiction-violet");
        assert_eq!(
            choose(Some("fiction-amber"), load).unwrap(),
            "fiction-amber"
        );
        assert_eq!(
            choose(None, |name| (name == "fiction-amber").then_some(2)).unwrap(),
            "fiction-amber"
        );
        assert_eq!(
            choose(None, |_| None).unwrap_err(),
            "没有可用 runner：槽位已满或资源冲突"
        );
        assert_eq!(choose(None, |_| Some(0)).unwrap(), "fiction-amber");
    }

    #[test]
    fn summary_names_state_in_chinese() {
        let rows = vec![
            Backend {
                name: "coder".into(),
                owner: "alice".into(),
                state: READY.into(),
                cwd: String::new(),
                context: String::new(),
            },
            Backend {
                name: "vision".into(),
                owner: "bob".into(),
                state: MOUNTED.into(),
                cwd: String::new(),
                context: String::new(),
            },
            Backend {
                name: "ada".into(),
                owner: "ada".into(),
                state: READY.into(),
                cwd: String::new(),
                context: String::new(),
            },
        ];
        let text = summary(&rows, "alice");
        assert_eq!(text, "ada 就绪，coder 就绪，vision 已挂（bob）");
        assert!(summary(&[], "alice").contains("还没挂"));
    }

    #[test]
    fn old_max_bridge_row_roundtrips_without_new_keys() {
        let dir = dir();
        let raw = r#"[{"name":"max-bridge","owner":"alice"}]"#;
        std::fs::write(dir.join("agents.json"), raw).unwrap();
        let mounts = load(&dir);
        assert_eq!(mounts["max-bridge"].owner, "alice");
        assert!(mounts["max-bridge"].cwd.is_empty());
        assert!(mounts["max-bridge"].context.is_empty());
        save(&dir, &mounts);
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("agents.json")).unwrap())
                .unwrap();
        let row = &saved.as_array().unwrap()[0];
        assert_eq!(row["name"], "max-bridge");
        assert_eq!(row["owner"], "alice");
        assert!(row.get("cwd").is_none(), "{row}");
        assert!(row.get("context").is_none(), "{row}");
    }

    #[test]
    fn cwd_and_context_persist_and_listing_hides_the_body() {
        let dir = dir();
        let work = dir.join("repo");
        let role = dir.join("role.md");
        std::fs::create_dir_all(&work).unwrap();
        let secret = "SECRET_ROLE_BODY 你是餐厅助手，不要写进房间";
        std::fs::write(&role, secret).unwrap();
        let cwd = std::fs::canonicalize(&work).unwrap();
        let context = std::fs::canonicalize(&role).unwrap();
        let mut mounts = HashMap::new();
        mounts.insert("max-bridge".into(), seat("alice"));
        mounts.insert(
            "max-restaurant".into(),
            Mount {
                owner: "alice".into(),
                cwd: cwd.display().to_string(),
                context: context.display().to_string(),
            },
        );
        save(&dir, &mounts);
        let loaded = load(&dir);
        assert_eq!(loaded["max-bridge"], seat("alice"));
        assert_eq!(loaded["max-restaurant"].cwd, cwd.display().to_string());
        assert_eq!(
            loaded["max-restaurant"].context,
            context.display().to_string()
        );
        let text = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(!text.contains("SECRET_ROLE_BODY"), "{text}");
        let rows = classify(&loaded, &HashSet::new(), |n| n == "alice", &HashSet::new());
        let listed = summary(&rows, "alice");
        assert!(listed.contains("max-restaurant 在线"), "{listed}");
        assert!(listed.contains(&crate::short_path(&cwd)), "{listed}");
        assert!(listed.contains("有上下文"), "{listed}");
        assert!(!listed.contains("SECRET_ROLE_BODY"), "{listed}");
        assert!(listed.contains("max-bridge 在线"), "{listed}");
        let note = mounted_note("alice", "max-restaurant", &loaded["max-restaurant"], true);
        assert!(note.contains("挂上 max-restaurant"), "{note}");
        assert!(note.contains(&crate::short_path(&context)), "{note}");
        assert!(!note.contains("SECRET_ROLE_BODY"), "{note}");
        let body = read_context(&loaded["max-restaurant"].context).unwrap();
        assert!(body.contains("SECRET_ROLE_BODY"));
        let missing = read_context(dir.join("gone.md").to_str().unwrap()).unwrap_err();
        assert!(missing.contains("上下文文件不存在"), "{missing}");
        assert!(!missing.contains("SECRET_ROLE_BODY"), "{missing}");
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
        let mounts = HashMap::from([("coder".to_string(), seat("alice"))]);
        assert!(paired(&data, &mounts).is_empty());
        assert!(!data.join("agents/coder.md").exists());
        assert_eq!(duty(&data, "coder").as_deref(), Some("修代码"));
        assert_eq!(paired(&data, &mounts), mounts);
        std::fs::remove_file(data.join("agents").join("coder.md")).unwrap();
        assert!(paired(&data, &mounts).is_empty());
        assert!(!data.join("agents/coder.md").exists());
        let restored = sync_authority_duty(&data, "coder").unwrap();
        assert_eq!(restored, "修代码");
        assert_eq!(duty(&data, "coder").as_deref(), Some("修代码"));
        assert_eq!(paired(&data, &mounts), mounts);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn parse_and_check_paths_accept_tilde_and_refuse_the_wrong_kind() {
        let dir = dir();
        let work = dir.join("repo");
        let role = dir.join("role.md");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(&role, "角色正文").unwrap();
        let home = std::env::var("HOME").expect("HOME");
        let nested = std::path::PathBuf::from(&home).join(format!(
            "rumi-tilde-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("role.md");
        std::fs::write(&file, "正文").unwrap();
        let rel = nested
            .strip_prefix(&home)
            .unwrap()
            .join("role.md")
            .display()
            .to_string();
        let typed = format!("~/{}", rel);
        let (cwd, context) = check_paths(Some(work.to_str().unwrap()), Some(&typed)).unwrap();
        assert_eq!(
            cwd.as_deref(),
            Some(crate::short_path(&std::fs::canonicalize(&work).unwrap()).as_str())
        );
        assert_eq!(
            context.as_deref(),
            Some(crate::short_path(&std::fs::canonicalize(&file).unwrap()).as_str())
        );
        let _ = std::fs::remove_dir_all(&nested);

        let bad_dir = check_paths(Some(role.to_str().unwrap()), None).unwrap_err();
        assert!(bad_dir.contains("工作目录不是文件夹"), "{bad_dir}");
        let missing = check_paths(Some(dir.join("nope").to_str().unwrap()), None).unwrap_err();
        assert!(missing.contains("工作目录不存在"), "{missing}");
        let bad_file = check_paths(None, Some(work.to_str().unwrap())).unwrap_err();
        assert!(bad_file.contains("上下文不是文件"), "{bad_file}");
        let no_file = check_paths(None, Some(dir.join("nope.md").to_str().unwrap())).unwrap_err();
        assert!(no_file.contains("上下文文件不存在"), "{no_file}");
        assert!(!bad_dir.contains("角色正文") && !bad_file.contains("角色正文"));

        assert_eq!(
            parse_agent("max-restaurant --cwd ~/Documents/GitHub/max-restaurant --context ~/.rumi/agents/max-restaurant.md")
                .unwrap(),
            AgentCmd::Mount {
                name: "max-restaurant".into(),
                cwd: Some("~/Documents/GitHub/max-restaurant".into()),
                context: Some("~/.rumi/agents/max-restaurant.md".into()),
            }
        );
        assert_eq!(parse_agent("").unwrap(), AgentCmd::List);
        assert_eq!(
            parse_agent("-coder").unwrap(),
            AgentCmd::Unmount {
                name: "coder".into()
            }
        );
        assert!(parse_agent("coder --cwd")
            .unwrap_err()
            .contains("缺少 --cwd"));
        assert!(parse_agent("coder --context")
            .unwrap_err()
            .contains("缺少 --context"));
        assert!(parse_agent("coder --cwd a --cwd b")
            .unwrap_err()
            .contains("重复的 --cwd"));
        assert!(parse_agent("coder --nope x")
            .unwrap_err()
            .contains("未知参数"));
        assert!(parse_agent("copilot").is_err());
        assert!(parse_agent("-coder --cwd a").is_err());
        assert!(parse_agent("\"no end").unwrap_err().contains("引号"));
        let mut kept = Mount {
            owner: "alice".into(),
            cwd: "/old".into(),
            context: "/role.md".into(),
        };
        assert!(!merge_place(&mut kept, None, None));
        assert_eq!(kept.cwd, "/old");
        assert!(merge_place(&mut kept, Some("/new".into()), None));
        assert_eq!(kept.cwd, "/new");
        assert_eq!(kept.context, "/role.md");
    }

    #[test]
    fn place_resolve_uses_execution_home_and_rejects_foreign_absolute_path() {
        let root = dir();
        let mount_home = root.join("fiction-home-mount");
        let run_home = root.join("fiction-home-run");
        let rel_repo = std::path::PathBuf::from("workspace/repo");
        let rel_role = std::path::PathBuf::from("roles/max-restaurant.md");
        std::fs::create_dir_all(mount_home.join(&rel_repo)).unwrap();
        if let Some(parent) = mount_home.join(&rel_role).parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(mount_home.join(&rel_role), "role").unwrap();
        std::fs::create_dir_all(run_home.join(&rel_repo)).unwrap();
        if let Some(parent) = run_home.join(&rel_role).parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(run_home.join(&rel_role), "role-run").unwrap();

        let canonical_repo = std::fs::canonicalize(mount_home.join(&rel_repo)).unwrap();
        let canonical_role = std::fs::canonicalize(mount_home.join(&rel_role)).unwrap();
        let saved_repo = shown_place(&canonical_repo, Some(&mount_home));
        let saved_role = shown_place(&canonical_role, Some(&mount_home));
        assert_eq!(saved_repo, "~/workspace/repo");
        assert_eq!(saved_role, "~/roles/max-restaurant.md");

        let resolved_repo = resolve_place_dir_with_home(&saved_repo, Some(&run_home)).unwrap();
        let resolved_role = resolve_place_file_with_home(&saved_role, Some(&run_home)).unwrap();
        assert_eq!(
            resolved_repo,
            std::fs::canonicalize(run_home.join("workspace/repo")).unwrap()
        );
        assert_eq!(
            resolved_role,
            std::fs::canonicalize(run_home.join("roles/max-restaurant.md")).unwrap()
        );

        let foreign_abs = canonical_repo.display().to_string();
        let _ = std::fs::remove_dir_all(&mount_home);
        let err = resolve_place_dir_with_home(&foreign_abs, Some(&run_home)).unwrap_err();
        assert!(err.contains("工作目录不存在"), "{err}");
        assert!(err.contains("改用 ~/... 重新挂载"), "{err}");
        assert!(
            !err.contains("sm0397") && !err.contains("briefguo"),
            "{err}"
        );
    }
}
