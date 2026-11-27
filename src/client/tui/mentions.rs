//! mentions responsibility extracted from the event loop.

use super::*;

pub(super) enum AgentRoute {
    Mine,
    Peer(String),
    Rumi,
    Bad(String),
}

pub(super) fn agent_route(ui: &UiState, text: &str) -> Option<AgentRoute> {
    let hit = find_mention(ui, text)?;
    let bots = super::agents::configured_bots();
    if rumi_core::protocol::is_rumi(&hit.token) {
        let body = mention_body(text, hit.start, hit.end);
        if body.is_empty() {
            return Some(AgentRoute::Bad(format!("用法 @{RUMI} 内容")));
        }
        return Some(AgentRoute::Rumi);
    }
    let online = hit.mine
        || ui.peers.iter().any(|p| p == &hit.token)
        || ui.agents.iter().any(|a| a == &hit.token)
        || ui.mounts.iter().any(|a| a == &hit.token)
        || ui
            .backends
            .iter()
            .any(|b| b.name == hit.token && crate::agent::backends::accepts(&b.state));
    if !online && !bots.iter().any(|name| name == &hit.token) {
        return Some(AgentRoute::Peer(hit.token));
    }
    let body = mention_body(text, hit.start, hit.end);
    if body.is_empty() {
        return Some(AgentRoute::Bad(format!("用法 @{} 内容", hit.token)));
    }
    if hit.mine {
        Some(AgentRoute::Mine)
    } else {
        Some(AgentRoute::Peer(hit.token))
    }
}

pub(super) fn find_mention(ui: &UiState, text: &str) -> Option<Mention> {
    let mut names = vec![
        "llm".to_string(),
        "rumi".to_string(),
        RUMI.to_string(),
        ui.name.clone(),
    ];
    names.extend(ui.peers.iter().cloned());
    names.extend(ui.agents.iter().cloned());
    names.extend(ui.mounts.iter().cloned());
    names.extend(ui.backends.iter().map(|b| b.name.clone()));
    names.extend(super::agents::configured_bots());
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();
    locate_mention(text, &names, &ui.name)
}
