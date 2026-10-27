//! Named copilot backends for one room.
//!
//! `agents.json` is the mount table (name → owner). It survives disconnect and
//! hub restart. Process liveness is not stored: the owner reports it with
//! `ClientMsg::Ready`, and it drops when that client leaves.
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
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::protocol::{valid_name, Backend, RUMI};

pub const MOUNTED: &str = "mounted";
pub const ONLINE: &str = "online";
pub const READY: &str = "ready";

#[derive(Serialize, Deserialize)]
struct MountRow {
    name: String,
    owner: String,
}

pub fn load(dir: &Path) -> HashMap<String, String> {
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
        out.entry(row.name).or_insert(row.owner);
    }
    out
}

pub fn save(dir: &Path, mounts: &HashMap<String, String>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut rows: Vec<MountRow> = mounts
        .iter()
        .map(|(name, owner)| MountRow {
            name: name.clone(),
            owner: owner.clone(),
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

fn keep_name(name: &str) -> bool {
    valid_name(name) && name != "copilot" && name != RUMI
}

/// Body of `agents/{name}.md`. Empty, missing, or an unnamed file is not a duty.
pub fn duty(dir: &Path, name: &str) -> Option<String> {
    if !keep_name(name) {
        return None;
    }
    let text = std::fs::read_to_string(dir.join("agents").join(format!("{name}.md"))).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Mount rows that also have a duty file. An md with no json row is not here.
pub fn paired(dir: &Path, mounts: &HashMap<String, String>) -> HashMap<String, String> {
    mounts
        .iter()
        .filter(|(name, _)| duty(dir, name).is_some())
        .map(|(name, owner)| (name.clone(), owner.clone()))
        .collect()
}

/// `peer_agents` are clients that joined with a copilot. `online` is "this
/// client is connected". `voice_ready` is mount names whose process answered.
pub fn classify(
    mounts: &HashMap<String, String>,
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
        if let Some(owner) = mounts.get(name) {
            let state = if !online(owner) {
                MOUNTED
            } else if voice_ready.contains(name) {
                READY
            } else {
                ONLINE
            };
            rows.push(Backend {
                name: name.to_string(),
                owner: owner.clone(),
                state: state.to_string(),
            });
            continue;
        }
        if online(name) {
            rows.push(Backend {
                name: name.to_string(),
                owner: name.to_string(),
                state: READY.to_string(),
            });
        }
    }
    rows
}

pub fn accepts(state: &str) -> bool {
    state == ONLINE || state == READY
}

/// Default Assign runner. Explicit names that are live clients still pass
/// through `reachable` even when they are not in `names` (chat-only peers).
pub fn choose_runner(
    explicit: Option<&str>,
    names: &[String],
    reachable: impl Fn(&str) -> bool,
    mounted: impl Fn(&str) -> bool,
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
        [one] => Ok((*one).to_string()),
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
        many => Err(format!("多个 runner，用 --to 指定: {}", many.join(", "))),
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
            if !row.owner.is_empty() && row.owner != me && row.owner != row.name {
                format!("{} {label}（{}）", row.name, row.owner)
            } else {
                format!("{} {label}", row.name)
            }
        })
        .collect();
    parts.join("，")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(mounts.get("coder").map(String::as_str), Some("alice"));
        assert_eq!(mounts.len(), 1);
        assert!(paired(&dir, &mounts).is_empty());
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::write(dir.join("agents").join("coder.md"), "  修代码\n").unwrap();
        std::fs::write(dir.join("agents").join("stray.md"), "没在清单里\n").unwrap();
        std::fs::write(dir.join("agents").join("scribe.md"), "   \n").unwrap();
        let live = paired(&dir, &mounts);
        assert_eq!(live.len(), 1);
        assert_eq!(live.get("coder").map(String::as_str), Some("alice"));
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
        mounts.insert("scribe".into(), "alice".into());
        mounts.insert("coder".into(), "alice".into());
        save(&dir, &mounts);
        let text = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(text.find("coder") < text.find("scribe"), "{text}");
        assert!(!dir.join("agents.json.tmp").exists());
        assert_eq!(load(&dir), mounts);
    }

    #[test]
    fn classify_splits_mounted_online_ready() {
        let mut mounts = HashMap::new();
        mounts.insert("coder".into(), "alice".into());
        mounts.insert("vision".into(), "bob".into());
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
            choose_runner(None, &names, reachable, mounted).unwrap(),
            "ada"
        );
        assert_eq!(
            choose_runner(Some("coder"), &names, reachable, mounted).unwrap_err(),
            "coder 已挂，主人不在"
        );
        assert_eq!(
            choose_runner(Some("ghost"), &names, reachable, mounted).unwrap_err(),
            "ghost 不在线"
        );
        assert_eq!(
            choose_runner(Some("bob"), &names, |n| n == "bob" || n == "ada", mounted).unwrap(),
            "bob",
            "在线的聊天客户端仍可被点名"
        );
        let away = vec!["coder".into(), "vision".into()];
        let err = choose_runner(None, &away, |_| false, mounted).unwrap_err();
        assert_eq!(err, "已挂的 agent 主人都不在: coder, vision");
        assert_eq!(
            choose_runner(None, &["coder".into()], |_| false, mounted).unwrap_err(),
            "coder 已挂，主人不在"
        );
        assert_eq!(
            choose_runner(None, &[], |_| false, |_| false).unwrap_err(),
            "没有在线 runner"
        );
        let err =
            choose_runner(None, &["ada".into(), "lee".into()], |_| true, |_| false).unwrap_err();
        assert_eq!(err, "多个 runner，用 --to 指定: ada, lee");
    }

    #[test]
    fn summary_names_state_in_chinese() {
        let rows = vec![
            Backend {
                name: "coder".into(),
                owner: "alice".into(),
                state: READY.into(),
            },
            Backend {
                name: "vision".into(),
                owner: "bob".into(),
                state: MOUNTED.into(),
            },
            Backend {
                name: "ada".into(),
                owner: "ada".into(),
                state: READY.into(),
            },
        ];
        let text = summary(&rows, "alice");
        assert_eq!(text, "ada 就绪，coder 就绪，vision 已挂（bob）");
        assert!(summary(&[], "alice").contains("还没挂"));
    }
}
