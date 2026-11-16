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
    ("fix", "一句话生成修复卡草稿", true),
    ("stop", "停掉当前任务", false),
    ("clear", "清空当前会话", false),
    ("compact", "压缩当前会话上下文", false),
    ("restart", "只重启当前 TUI", false),
    ("reload", "重启本机 hub 和 TUI，不编译", false),
    ("update", "编译、安装并重启本机 hub 和 TUI", false),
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
                for hit in agent_hits(ui, typed, *start, *end) {
                    if let Some(peer) = hits.iter_mut().find(|peer| peer.replace == hit.replace) {
                        if !hit.hint.is_empty() {
                            if !peer.hint.is_empty() {
                                peer.hint.push_str(" · ");
                            }
                            peer.hint.push_str(&hit.hint);
                        }
                    } else {
                        hits.push(hit);
                    }
                }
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
        if let Some((_, device, agent)) = crate::protocol::device_agent_parts(&name) {
            let alias = agent.trim();
            if alias.is_empty() || alias == ui.name || crate::protocol::is_rumi(alias) {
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
            crate::protocol::is_rumi(typed) || found[0].show.trim_start_matches('@') == typed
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
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[test]
    fn at_completion_merges_contact_and_device_sources() {
        for devices in [vec!["desk-a"], vec!["desk-a", "desk-b"]] {
            let mut ui = sample();
            ui.peers.push("纪朋元".into());
            ui.devices.push(Device {
                name: "纪朋元".into(),
                device: "desk-a".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
            });
            ui.backends = devices
                .iter()
                .map(|device| Backend {
                    name: crate::protocol::device_agent_target("纪朋元", device, "纪朋元"),
                    owner: "纪朋元".into(),
                    state: "online".into(),
                    cwd: String::new(),
                    context: String::new(),
                })
                .collect();
            ui.input = "@纪".into();
            ui.cursor = ui.input.chars().count();
            let candidates = hits(&ui);
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].show, "@纪朋元");
            assert!(candidates[0].hint.contains(&presence_hint(&ui, "纪朋元")));
            for device in devices {
                assert!(candidates[0].hint.contains(device));
            }
            press(&mut ui, tab());
            assert_eq!(ui.input, "@纪朋元 ");
            ui.input.push_str("你好");
            let text = ui.input.clone();
            assert!(matches!(agent_route(&ui, &text),
                Some(AgentRoute::Peer(name)) if name == "纪朋元"));
            let (tx, mut rx) = mpsc::channel(1);
            handle_cmd(&mut ui, &text, Some(&tx), &mut None);
            assert!(matches!(rx.try_recv().unwrap(),
                ClientMsg::Say { runner: Some(name), ask: true, .. } if name == "纪朋元"));
        }
    }

    #[test]
    fn at_completion_keeps_distinct_contacts_and_prefix_filtering() {
        let mut ui = sample();
        ui.peers.push("bobby".into());
        ui.backends = ["bob", "bobby"]
            .into_iter()
            .map(|name| Backend {
                name: crate::protocol::device_agent_target(name, "desk", name),
                owner: name.into(),
                state: "online".into(),
                cwd: String::new(),
                context: String::new(),
            })
            .collect();
        ui.input = "@b".into();
        ui.cursor = 2;
        let names: Vec<_> = hits(&ui).into_iter().map(|hit| hit.show).collect();
        assert_eq!(names, ["@bob", "@bobby"]);
        ui.input = "@bobb".into();
        ui.cursor = 5;
        press(&mut ui, tab());
        assert_eq!(ui.input, "@bobby ");
        ui.input = "@bob".into();
        ui.cursor = 4;
        ui.peers.retain(|name| name != "bobby");
        ui.backends.retain(|backend| backend.owner != "bobby");
        assert!(hits(&ui).is_empty());
    }

    #[test]
    fn device_tools_at_list_and_enter_preserve_the_exact_device_target() {
        let mut ui = sample();
        let a = crate::protocol::device_agent_target("test-owner", "desk-a", "test-agent");
        let b = crate::protocol::device_agent_target("test-owner", "desk-b", "test-agent");
        ui.backends = [a.clone(), b.clone()]
            .into_iter()
            .map(|name| Backend {
                name,
                owner: "test-owner".into(),
                state: "online".into(),
                cwd: String::new(),
                context: String::new(),
            })
            .collect();
        ui.input = "@".into();
        ui.cursor = 1;
        let merged: Vec<_> = hits(&ui).into_iter().collect();
        assert!(merged.iter().any(|h| h.replace == "@test-agent "));
        assert!(merged
            .iter()
            .any(|h| h.replace == "@test-agent " && h.hint == "设备: desk-a、desk-b"));
        assert!(!merged.iter().any(|h| h.replace == format!("@{a} ")));
        assert!(!merged.iter().any(|h| h.replace == format!("@{b} ")));
        ui.input = "@test-owner/".into();
        ui.cursor = ui.input.chars().count();
        let candidates: Vec<_> = hits(&ui).into_iter().map(|h| h.replace).collect();
        assert!(candidates.contains(&format!("@{a} ")));
        assert!(candidates.contains(&format!("@{b} ")));
        ui.input = format!("@{b} run on desk-b");
        ui.cursor = ui.input.chars().count();
        assert!(
            matches!(agent_route(&ui, &ui.input), Some(AgentRoute::Peer(ref name)) if name == &b)
        );
        let (tx, mut rx) = mpsc::channel(2);
        let text = ui.input.clone();
        handle_cmd(&mut ui, &text, Some(&tx), &mut None);
        assert!(matches!(rx.try_recv().unwrap(),
            ClientMsg::Say { runner:Some(target), ask:true, .. } if target == b));
        ui.backends.clear();
        assert!(matches!(agent_route(&ui, &format!("@{b} retry")),
            Some(AgentRoute::Bad(ref reason)) if reason.contains("不在线")));
    }

    #[test]
    fn tab_prefers_completion_and_backtab_selects_previous() {
        let mut ui = sample();
        for (input, completed) in [
            ("/up", "/update"),
            ("@b", "@bob "),
            ("/name ", "/name mbp "),
        ] {
            ui.input = input.into();
            ui.cursor = ui.input.chars().count();
            press(&mut ui, tab());
            assert_eq!(ui.input, completed);
            assert!(ui.tasks.page == tasks::Page::Current);
        }
        ui.input = "/".into();
        ui.cursor = 1;
        let last = hits(&ui).last().unwrap().replace.clone();
        press(
            &mut ui,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        assert_eq!(ui.input, "/");
        assert!(ui.tasks.page == tasks::Page::Current);
        press(&mut ui, tab());
        assert_eq!(ui.input, last);
        assert!(ui.tasks.page == tasks::Page::Current);
    }

    #[test]
    fn slash_and_at_complete() {
        let mut ui = sample();
        ui.input = "/up".into();
        ui.cursor = 3;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/update");

        ui.input = "@b".into();
        ui.cursor = 2;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@bob ");

        ui.input = "/name ".into();
        ui.cursor = 6;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/name mbp ");
    }

    #[test]
    fn at_list_hides_self() {
        let mut ui = sample();
        ui.input = "@".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(!shows.iter().any(|s| s == "@alice"), "{shows:?}");
        assert!(shows.iter().any(|s| s == "@bob"), "{shows:?}");
        assert!(shows.iter().any(|s| s == "@rumi-bot"), "{shows:?}");
        assert!(
            !shows.iter().any(|s| s == "@copilot" || s == "@rumi"),
            "{shows:?}"
        );

        ui.input = "/name ".into();
        ui.cursor = 6;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(shows.iter().any(|s| s == "alice"), "{shows:?}");
    }

    #[test]
    fn unnamed_names_from_slash_and_tab_fills_host() {
        let mut ui = sample();
        ui.name.clear();
        ui.peers.clear();
        ui.host_name = "mbp".into();
        press(&mut ui, tab());
        assert_eq!(ui.input, "/mbp");
        ui.input = "/".into();
        ui.cursor = 1;
        press(&mut ui, tab());
        assert_eq!(ui.input, "/mbp");
        press(&mut ui, enter());
        assert_eq!(ui.want_join.as_deref(), Some("mbp"));

        ui.want_join = None;
        ui.name.clear();
        let mut inflight = None;
        handle_cmd(&mut ui, "/name", None, &mut inflight);
        assert_eq!(ui.want_join.as_deref(), Some("mbp"));

        ui.want_join = None;
        handle_cmd(&mut ui, "/name 奇犽", None, &mut inflight);
        assert_eq!(ui.want_join.as_deref(), Some("奇犽"));

        ui.want_join = None;
        ui.input = "/name ".into();
        ui.cursor = ui.input.chars().count();
        press(&mut ui, tab());
        assert_eq!(ui.input, "/name mbp ");

        handle_cmd(&mut ui, "你好", None, &mut inflight);
        assert_eq!(ui.toast, "先 /name 起名");

        let (tx, mut rx) = mpsc::channel(1);
        ui.name = "alice".into();
        handle_cmd(&mut ui, "/name ada", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Rename { name } => assert_eq!(name, "ada"),
            other => panic!("{other:?}"),
        }
        assert!(ui.want_join.is_none());
    }

    #[test]
    fn at_agent_completes_and_asks() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        ui.input = "@r".into();
        ui.cursor = 2;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@rumi-bot ");

        ui.input = "@copilot 看一下".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "@copilot 看一下");
                assert_eq!(prompt_text(&text), "看一下");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
            }
            other => panic!("{other:?}"),
        }

        ui.input = "@bob 看".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "@bob 看");
                assert_eq!(prompt_text(&text), "看");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some("bob"));
            }
            other => panic!("{other:?}"),
        }

        ui.peers.retain(|p| p != "bob");
        ui.input = "@bob hi".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("不在线"), "{}", ui.toast);

        for (input, text, runner) in [
            ("看一下 @copilot", "看一下", Some(RUMI)),
            ("帮我 @copilot 看一下", "帮我 看一下", Some(RUMI)),
            ("看一下@copilot", "看一下", Some(RUMI)),
            ("帮我@copilot看一下", "帮我 看一下", Some(RUMI)),
            ("看 @bob", "看", Some("bob")),
            ("看一下 @rumi", "看一下", Some(RUMI)),
            ("看一下 @rumi-bot", "看一下", Some(RUMI)),
        ] {
            ui.peers = vec!["alice".into(), "bob".into()];
            ui.input = input.into();
            ui.cursor = ui.input.chars().count();
            room_key(
                &mut ui,
                enter(),
                &mut hist,
                &mut pos,
                Some(&tx),
                &mut inflight,
            );
            match rx.try_recv().unwrap() {
                ClientMsg::Say {
                    text: got,
                    ask,
                    runner: got_runner,
                    ..
                } => {
                    assert_eq!(got, input, "{input}");
                    assert_eq!(prompt_text(&got), text, "{input}");
                    assert!(ask, "{input}");
                    assert_eq!(got_runner.as_deref(), runner, "{input}");
                }
                other => panic!("{input}: {other:?}"),
            }
        }

        ui.input = "user@bob.com".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "user@bob.com");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
            }
            other => panic!("{other:?}"),
        }
    }
}
