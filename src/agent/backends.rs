//! 执行器（backend）枚举与派单选人。
//!
//! 提示词不在这里：执行器的 duty 正文与 rules 归属都挂在 bot 上，见
//! `crate::agent::tools::bot`（`bots/{bot}/duty.md` 与 bot 记录的 `rules_scope`）。
//!
//! `online` — the client is here, process not confirmed yet.
//! `ready` — the process has answered. Assign / @name land on it.

use std::collections::HashSet;

use rumi_core::protocol::Backend;

pub const ONLINE: &str = "online";
pub const READY: &str = "ready";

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
