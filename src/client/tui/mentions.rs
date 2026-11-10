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
    if crate::protocol::is_rumi(&hit.token) {
        let body = mention_body(text, hit.start, hit.end);
        if body.is_empty() {
            return Some(AgentRoute::Bad(format!("用法 @{RUMI} 内容")));
        }
        return Some(AgentRoute::Rumi);
    }
    let owned_here = ui.mounts.iter().any(|n| n == &hit.token);
    let away = !owned_here
        && ui
            .backends
            .iter()
            .any(|b| b.name == hit.token && b.state == crate::agent::backends::MOUNTED);
    if away {
        return Some(AgentRoute::Bad(format!("{} 已挂，主人不在", hit.token)));
    }
    let online = hit.mine
        || ui.peers.iter().any(|p| p == &hit.token)
        || ui.agents.iter().any(|a| a == &hit.token)
        || ui.mounts.iter().any(|a| a == &hit.token)
        || ui
            .backends
            .iter()
            .any(|b| b.name == hit.token && crate::agent::backends::accepts(&b.state));
    if !online {
        return Some(AgentRoute::Bad(format!("{} 不在线", hit.token)));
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
        "copilot".to_string(),
        "rumi".to_string(),
        RUMI.to_string(),
        ui.name.clone(),
    ];
    names.extend(ui.peers.iter().cloned());
    names.extend(ui.agents.iter().cloned());
    names.extend(ui.mounts.iter().cloned());
    names.extend(ui.backends.iter().map(|b| b.name.clone()));
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();
    locate_mention(text, &names, &ui.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::tests::sample;

    #[test]
    fn device_agent_completion_routes_message_and_task_to_selected_device() {
        let mut ui = sample();
        let targets: Vec<_> = ["mist-island", "kite-garden"]
            .iter()
            .map(|device| crate::protocol::device_agent_target("test-owner", device, "test-agent"))
            .collect();
        ui.backends = targets
            .iter()
            .map(|target| Backend {
                name: target.clone(),
                owner: "test-owner".into(),
                state: "online".into(),
                cwd: String::new(),
                context: String::new(),
            })
            .collect();
        let (tx, mut rx) = mpsc::channel(4);
        for target in &targets {
            ui.input = "@test-owner/".into();
            ui.cursor = ui.input.chars().count();
            let candidates = hits(&ui);
            assert_eq!(candidates.len(), 2);
            let hit = candidates
                .iter()
                .find(|hit| hit.replace == format!("@{target} "))
                .unwrap();
            apply_hit(&mut ui, hit);
            ui.input.push_str("verify selected device");
            let text = ui.input.clone();
            assert!(
                matches!(agent_route(&ui, &text), Some(AgentRoute::Peer(ref name)) if name == target)
            );
            handle_cmd(&mut ui, &text, Some(&tx), &mut None);
            assert!(matches!(rx.try_recv().unwrap(),
                ClientMsg::Say { runner: Some(runner), ask: true, .. } if &runner == target));
            super::super::tasks::send(&mut ui, Some(&tx), &text, false);
            assert!(matches!(rx.try_recv().unwrap(),
                ClientMsg::Task { runner, text, .. }
                    if &runner == target && text == "verify selected device"));
        }
        ui.backends.clear();
        assert!(matches!(
            agent_route(&ui, &format!("@{} retry", targets[0])),
            Some(AgentRoute::Bad(reason)) if reason.contains("不在线")
        ));
    }
}
