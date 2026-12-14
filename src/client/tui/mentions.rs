//! mentions responsibility extracted from the event loop.

use super::*;

pub(super) enum AgentRoute {
    Executor(String),
    Rumi,
    Bad(String),
}

pub(super) fn agent_route(ui: &UiState, text: &str) -> Option<AgentRoute> {
    let hit = find_mention(ui, text)?;
    if rumi_core::protocol::is_rumi(&hit.token) {
        let body = mention_body(text, hit.start, hit.end);
        if body.is_empty() {
            return Some(AgentRoute::Bad(format!("用法 @{RUMI} 内容")));
        }
        return Some(AgentRoute::Rumi);
    }
    if hit.token.contains('/') {
        return Some(AgentRoute::Bad("@ 目标须使用执行器名".into()));
    }
    let body = mention_body(text, hit.start, hit.end);
    if body.is_empty() {
        return Some(AgentRoute::Bad(format!("用法 @{} 内容", hit.token)));
    }
    Some(AgentRoute::Executor(hit.token))
}

pub(super) fn executor_names(ui: &UiState) -> Vec<String> {
    let mut names = vec![RUMI.to_string()];
    names.extend(ui.agents.iter().cloned());
    names.extend(
        ui.backends
            .iter()
            .filter(|b| b.accepts_jobs())
            .map(|b| b.name.clone()),
    );
    names.extend(super::agents::configured_executors());
    names.retain(|name| rumi_core::protocol::valid_runner(name));
    names.sort();
    names.dedup();
    names
}

pub(super) fn find_mention(ui: &UiState, text: &str) -> Option<Mention> {
    let mut names = executor_names(ui);
    names.push("llm".into());
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    locate_mention(text, &names)
}
