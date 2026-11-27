//! completion responsibility extracted from the event loop.

use super::*;

pub(super) fn complete_input(ui: &mut UiState) {
    sync_comp(ui);
    if let Some(hit) = selected(ui) {
        apply_hit(ui, &hit);
    } else if ui.name.is_empty() && ui.input.is_empty() && valid_name(&ui.host_name) {
        ui.input = format!("/{}", ui.host_name);
        ui.cursor = ui.input.chars().count();
    }
}

pub(super) struct Hit {
    pub(super) show: String,
    pub(super) hint: String,
    pub(super) replace: String,
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) enum Slot {
    Cmd {
        typed: String,
        start: usize,
        end: usize,
    },
    At {
        typed: String,
        start: usize,
        end: usize,
        bare: bool,
    },
    Name {
        typed: String,
        start: usize,
        end: usize,
    },
}

pub(super) const CMDS: &[(&str, &str, bool)] = &[
    ("name", "起名或改名", true),
    ("agent", "列出、挂载或卸载 agent", true),
    ("stop", "停掉当前任务", false),
    ("clear", "清空当前会话", false),
    ("compact", "压缩当前会话上下文", false),
    ("restart", "只重启当前 TUI", false),
    (
        "reload",
        "空闲后重载旧版本本机 hub 和当前 TUI，不编译",
        false,
    ),
    ("update", "拉取主线并原子安装新版本（默认不重启）", false),
    ("help", "查看命令提示", false),
    ("quit", "退出客户端", false),
];

pub(super) fn hits(ui: &UiState) -> Vec<Hit> {
    let Some(slot) = slot(&ui.input, ui.cursor) else {
        return Vec::new();
    };
    let found = hits_for(ui, &slot);
    if already_complete(&slot, &found) {
        return Vec::new();
    }
    found
}

pub(super) fn hits_for(ui: &UiState, slot: &Slot) -> Vec<Hit> {
    match slot {
        Slot::Cmd { typed, start, end } => cmd_hits(ui, typed, *start, *end),
        Slot::At {
            typed,
            start,
            end,
            bare,
        } => {
            let mut hits = peer_hits(ui, typed, *start, *end, !bare);
            if !bare {
                hits.extend(agent_hits(ui, typed, *start, *end));
            }
            hits
        }
        Slot::Name { typed, start, end } => name_arg_hits(ui, typed, *start, *end),
    }
}

pub(super) fn cmd_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = Vec::new();
    if ui.name.is_empty() {
        if let Some(hit) = host_hit(ui, typed, start, end, true) {
            hits.push(hit);
        }
    }
    let mut cmds: Vec<_> = CMDS
        .iter()
        .filter(|(c, _, _)| c.starts_with(typed))
        .collect();
    if ui.name.is_empty() {
        cmds.sort_by_key(|(c, _, _)| (*c != "name", *c));
    }
    hits.extend(cmds.into_iter().map(|(c, hint, takes)| Hit {
        show: format!("/{c}"),
        hint: (*hint).to_string(),
        replace: if *takes {
            format!("/{c} ")
        } else {
            format!("/{c}")
        },
        start,
        end,
    }));
    hits
}

pub(super) fn name_arg_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = peer_hits(ui, typed, start, end, false);
    if naming_arg(&ui.input) {
        if let Some(hit) = host_hit(ui, typed, start, end, false) {
            if !hits.iter().any(|h| h.show == hit.show) {
                hits.insert(0, hit);
            }
        }
    }
    hits
}

pub(super) fn host_hit(
    ui: &UiState,
    typed: &str,
    start: usize,
    end: usize,
    slash: bool,
) -> Option<Hit> {
    if !valid_name(&ui.host_name) || !ui.host_name.starts_with(typed) {
        return None;
    }
    let name = ui.host_name.as_str();
    Some(Hit {
        show: if slash {
            format!("/{name}")
        } else {
            name.to_string()
        },
        hint: "本机".into(),
        replace: if slash {
            format!("/{name}")
        } else {
            format!("{name} ")
        },
        start,
        end,
    })
}

pub(super) fn naming_arg(input: &str) -> bool {
    let cmd = input.split_whitespace().next().unwrap_or("");
    matches!(cmd, "/名称" | "/name")
}

pub(super) fn agent_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let slash_scoped = typed.contains('/');
    let mut names = vec![RUMI.to_string()];
    let mut qualified_devices: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<String>,
    > = std::collections::BTreeMap::new();
    for name in extra_agents(ui) {
        if slash_scoped {
            names.push(name);
            continue;
        }
        if let Some((_, device, agent)) = rumi_core::protocol::device_agent_parts(&name) {
            let alias = agent.trim();
            if alias.is_empty()
                || alias == ui.name
                || ui.peers.iter().any(|peer| peer == alias)
                || rumi_core::protocol::is_rumi(alias)
            {
                continue;
            }
            if !device.trim().is_empty() {
                qualified_devices
                    .entry(alias.to_string())
                    .or_default()
                    .insert(device.trim().to_string());
            }
            names.push(alias.to_string());
        } else {
            names.push(name);
        }
    }
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| name.starts_with(typed))
        .map(|name| Hit {
            show: format!("@{name}"),
            hint: if slash_scoped {
                String::new()
            } else {
                qualified_devices
                    .get(&name)
                    .filter(|devices| !devices.is_empty())
                    .map(|devices| {
                        format!(
                            "设备: {}",
                            devices.iter().cloned().collect::<Vec<_>>().join("、")
                        )
                    })
                    .unwrap_or_default()
            },
            replace: format!("@{name} "),
            start,
            end,
        })
        .collect()
}

pub(super) fn peer_hits(
    ui: &UiState,
    typed: &str,
    start: usize,
    end: usize,
    with_at: bool,
) -> Vec<Hit> {
    let mut names: Vec<&str> = ui
        .peers
        .iter()
        .map(|s| s.as_str())
        .filter(|p| p.starts_with(typed) && !(with_at && *p == ui.name))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| Hit {
            show: if with_at {
                format!("@{name}")
            } else {
                name.to_string()
            },
            hint: if with_at && ui.devices.is_empty() {
                String::new()
            } else {
                presence_hint(ui, name)
            },
            replace: if with_at {
                format!("@{name} ")
            } else {
                format!("{name} ")
            },
            start,
            end,
        })
        .collect()
}

pub(super) fn already_complete(slot: &Slot, found: &[Hit]) -> bool {
    if found.len() != 1 {
        return false;
    }
    match slot {
        Slot::Cmd { typed, .. } => {
            CMDS.iter().any(|(c, _, _)| *c == typed) || found[0].show == format!("/{typed}")
        }
        Slot::At { typed, .. } => {
            rumi_core::protocol::is_rumi(typed) || found[0].show.trim_start_matches('@') == typed
        }
        Slot::Name { typed, .. } => found[0].show == *typed,
    }
}

pub(super) fn pending_completion(ui: &UiState) -> Option<Hit> {
    let slot = slot(&ui.input, ui.cursor)?;
    let found = hits_for(ui, &slot);
    if found.is_empty() || already_complete(&slot, &found) {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    found.into_iter().nth(i)
}

pub(super) fn selected(ui: &UiState) -> Option<Hit> {
    let found = hits(ui);
    if found.is_empty() {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    Some(found.into_iter().nth(i).unwrap())
}

pub(super) fn apply_hit(ui: &mut UiState, hit: &Hit) {
    let start = byte_at(&ui.input, hit.start);
    let end = byte_at(&ui.input, hit.end);
    ui.input.replace_range(start..end, &hit.replace);
    ui.cursor = hit.start + hit.replace.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
}

pub(super) fn sync_comp(ui: &mut UiState) {
    let key = match slot(&ui.input, ui.cursor) {
        Some(Slot::Cmd { typed, .. }) => format!("/{typed}"),
        Some(Slot::At { typed, bare, .. }) => format!("@{typed}:{bare}"),
        Some(Slot::Name { typed, .. }) => format!("n:{typed}"),
        None => String::new(),
    };
    if ui.comp_key != key {
        ui.comp_key = key;
        ui.comp_i = 0;
    }
    let n = hits(ui).len();
    if n == 0 {
        ui.comp_i = 0;
    } else if ui.comp_i >= n {
        ui.comp_i = n - 1;
    }
}

pub(super) fn slot(input: &str, cursor: usize) -> Option<Slot> {
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let (start, end) = word_bounds(&chars, cursor);
    if start == end {
        return gap_name_slot(&chars, cursor);
    }
    let word: String = chars[start..end].iter().collect();
    if start == 0 {
        if let Some(typed) = word.strip_prefix('/') {
            return Some(Slot::Cmd {
                typed: typed.to_string(),
                start,
                end,
            });
        }
    }
    let bare = name_cmd_before(&chars, start);
    if let Some(typed) = word.strip_prefix('@') {
        return Some(Slot::At {
            typed: typed.to_string(),
            start,
            end,
            bare,
        });
    }
    if bare {
        return Some(Slot::Name {
            typed: word,
            start,
            end,
        });
    }
    None
}

pub(super) fn word_bounds(chars: &[char], cursor: usize) -> (usize, usize) {
    let mut start = cursor;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = cursor;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    (start, end)
}

pub(super) fn gap_name_slot(chars: &[char], cursor: usize) -> Option<Slot> {
    if cursor == 0 || !chars.get(cursor - 1).is_some_and(|c| c.is_whitespace()) {
        return None;
    }
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return None;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() {
        return None;
    }
    Some(Slot::Name {
        typed: String::new(),
        start: cursor,
        end: cursor,
    })
}

pub(super) fn name_cmd_before(chars: &[char], word_start: usize) -> bool {
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    if i > word_start {
        return false;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return false;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i == word_start
}

pub(super) fn is_name_cmd(word: &str) -> bool {
    matches!(word, "/name" | "/名称")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_completion_excludes_task_and_chat_commands() {
        let shows = |input: &str| {
            let mut ui = crate::client::tui::tests::sample();
            ui.input = input.into();
            ui.cursor = input.chars().count();
            cmd_hits(&ui, input.trim_start_matches('/'), 0, ui.cursor)
                .into_iter()
                .map(|hit| hit.show)
                .collect::<Vec<_>>()
        };
        let ta = shows("/ta");
        assert!(!ta.iter().any(|show| show == "/task"));
        let task = shows("/task");
        assert!(!task.iter().any(|show| show == "/task"));
        let ch = shows("/ch");
        assert!(!ch.iter().any(|show| show == "/chat"));
    }
}
