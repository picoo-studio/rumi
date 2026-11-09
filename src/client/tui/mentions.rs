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

pub(super) struct Mention {
    pub(super) token: String,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) mine: bool,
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

pub(super) fn locate_mention(text: &str, names: &[String], me: &str) -> Option<Mention> {
    let mut i = 0;
    while i < text.len() {
        let rel = text[i..].find('@')?;
        let at = i + rel;
        if !lead_boundary(text, at) {
            i = at + 1;
            continue;
        }
        let after = &text[at + 1..];
        if let Some(name) = names
            .iter()
            .find(|n| after.starts_with(n.as_str()) && trail_boundary(text, at + 1 + n.len()))
        {
            return Some(Mention {
                mine: name == "copilot" || name == me,
                end: skip_punct(text, at + 1 + name.len()),
                token: name.clone(),
                start: at,
            });
        }
        if token_start(text, at) {
            let raw = after.split(char::is_whitespace).next().unwrap_or("");
            let token = raw.trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
            let qualified = crate::protocol::is_device_agent_target(token);
            if !token.is_empty() && (qualified || valid_name(token)) {
                return Some(Mention {
                    end: skip_punct(text, at + 1 + token.len()),
                    token: token.to_string(),
                    start: at,
                    mine: false,
                });
            }
        }
        i = at + 1;
    }
    None
}

/// 对话记录留原话。问模型时才拿掉 @，免得把路由记号当问题。
pub(super) fn prompt_text(text: &str) -> String {
    let names = vec![RUMI.to_string(), "copilot".to_string(), "rumi".to_string()];
    match locate_mention(text, &names, "") {
        Some(hit) => mention_body(text, hit.start, hit.end),
        None => text.to_string(),
    }
}

pub(super) fn mention_body(text: &str, start: usize, end: usize) -> String {
    let before = text[..start].trim();
    let after = text[end..].trim();
    match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_string(),
        (_, true) => before.to_string(),
        _ => format!("{before} {after}"),
    }
}

pub(super) fn lead_boundary(text: &str, at: usize) -> bool {
    at == 0 || !name_cont(text[..at].chars().next_back().unwrap())
}

pub(super) fn trail_boundary(text: &str, end: usize) -> bool {
    end >= text.len() || !name_cont(text[end..].chars().next().unwrap())
}

pub(super) fn token_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().unwrap().is_whitespace()
}

pub(super) fn name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

pub(super) fn skip_punct(text: &str, mut end: usize) -> usize {
    while end < text.len() {
        let ch = text[end..].chars().next().unwrap();
        if "，。！？、,.!?:：;；".contains(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    end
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
