//! agents responsibility extracted from the event loop.

use super::*;

pub(super) fn machine_name() -> String {
    let raw = cmd_trim("scutil", &["--get", "ComputerName"])
        .or_else(|| cmd_trim("hostname", &["-s"]))
        .unwrap_or_else(|| "rumi".into());
    sanitize_name(&raw)
}

pub(super) fn cmd_trim(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub(super) fn sanitize_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '/')
        .take(24)
        .collect();
    if valid_name(&s) {
        s
    } else {
        "local".into()
    }
}

pub(super) fn local_agent(name: &str) -> bool {
    match crate::data_dir() {
        Some(dir) => crate::agent::backends::duty(dir, name).is_some(),
        None => true,
    }
}

pub(super) fn extra_agents(ui: &UiState) -> Vec<String> {
    let mut names: Vec<String> = ui.agents.clone();
    names.extend(
        ui.backends
            .iter()
            .filter(|b| b.name.contains('/'))
            .map(|b| b.name.clone()),
    );
    names.extend(ui.mounts.iter().filter(|n| local_agent(n)).cloned());
    names.retain(|n| {
        n != &ui.name && !crate::protocol::is_rumi(n) && !ui.peers.iter().any(|p| p == n)
    });
    names.sort();
    names.dedup();
    names
}

pub(super) fn warm_mounted(name: &str, cwd: &std::path::Path) {
    if name == RUMI || !local_agent(name) {
        return;
    }
    let shown = crate::short_path(cwd);
    let resolved = match crate::agent::backends::resolve_place_dir(&cwd.display().to_string()) {
        Ok(path) => path,
        Err(e) => {
            crate::log_err_here(&format!("{name} 挂进程前路径校验失败：{e}"));
            return;
        }
    };
    let bin = copilot::which_bin();
    let voice = name.to_string();
    let cwd = resolved;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if let Err(e) = copilot::warm_voice(&voice, bin, &cwd).await {
                crate::log_err_here(&format!("{voice} 挂进程失败（{shown}）: {e}"));
            }
        });
    }
}

pub(super) fn voice_dir(
    ui: &UiState,
    name: &str,
    fallback: &std::path::Path,
) -> std::path::PathBuf {
    let Some(raw) = ui
        .places
        .get(name)
        .map(|p| p.cwd.as_str())
        .filter(|s| !s.is_empty())
    else {
        return fallback.to_path_buf();
    };
    match crate::agent::backends::resolve_place_dir(raw) {
        Ok(path) => path,
        Err(e) => {
            crate::log_err_here(&format!("{name} Place 解析失败：{e}"));
            std::path::PathBuf::from(raw)
        }
    }
}

pub(super) fn voice_context(ui: &UiState, name: &str) -> Option<String> {
    ui.places.get(name).and_then(|p| {
        if p.context.is_empty() {
            None
        } else {
            Some(p.context.clone())
        }
    })
}

pub(super) fn sync_places(ui: &mut UiState) {
    for row in &ui.backends {
        let slot = ui.places.entry(row.name.clone()).or_default();
        slot.cwd = row.cwd.clone();
        slot.context = row.context.clone();
    }
}

pub(super) fn remember_place(
    ui: &mut UiState,
    name: &str,
    cwd: Option<&str>,
    context: Option<&str>,
) {
    let slot = ui.places.entry(name.to_string()).or_default();
    if let Some(cwd) = cwd {
        slot.cwd = cwd.to_string();
    }
    if let Some(context) = context {
        slot.context = context.to_string();
    }
}

pub(super) fn agent_list(ui: &UiState) -> String {
    let mut rows = ui.backends.clone();
    for name in &ui.mounts {
        if rows.iter().any(|row| &row.name == name) || !local_agent(name) {
            continue;
        }
        let place = ui.places.get(name);
        rows.push(Backend {
            name: name.clone(),
            owner: ui.name.clone(),
            state: crate::agent::backends::ONLINE.into(),
            cwd: place.map(|p| p.cwd.clone()).unwrap_or_default(),
            context: place.map(|p| p.context.clone()).unwrap_or_default(),
        });
    }
    for row in &mut rows {
        if let Some(place) = ui.places.get(&row.name) {
            if !place.cwd.is_empty() {
                row.cwd = place.cwd.clone();
            }
            if !place.context.is_empty() {
                row.context = place.context.clone();
            }
        }
        if ui.mounts.iter().any(|name| name == &row.name) && copilot::voice_ready(&row.name) {
            row.state = crate::agent::backends::READY.into();
        }
    }
    crate::agent::backends::summary(&rows, &ui.name)
}

pub(super) fn mount_agent(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    let cmd = match crate::agent::backends::parse_agent(arg) {
        Ok(cmd) => cmd,
        Err(e) => {
            ui.toast = e;
            return;
        }
    };
    match cmd {
        crate::agent::backends::AgentCmd::List => {
            ui.toast = agent_list(ui);
        }
        crate::agent::backends::AgentCmd::Unmount { name } => {
            let Some(tx) = net_tx else {
                ui.toast = "没连上，卸不下".into();
                return;
            };
            ui.mounts.retain(|n| n != &name);
            ui.places.remove(&name);
            if ui.rewarm.as_deref() == Some(name.as_str()) {
                ui.rewarm = None;
            }
            ui.drop_voice = Some(name.clone());
            let _ = tx.try_send(ClientMsg::Mount {
                name: name.clone(),
                on: false,
                cwd: None,
                context: None,
            });
            ui.toast = format!("卸下 {name}");
        }
        crate::agent::backends::AgentCmd::Mount { name, cwd, context } => {
            let (cwd, context) =
                match crate::agent::backends::check_paths(cwd.as_deref(), context.as_deref()) {
                    Ok(pair) => pair,
                    Err(e) => {
                        ui.toast = e;
                        return;
                    }
                };
            let Some(tx) = net_tx else {
                ui.toast = "没连上，挂不上".into();
                return;
            };
            let fresh = !ui.mounts.iter().any(|n| n == &name);
            if fresh {
                if ui
                    .mounts
                    .iter()
                    .filter(|name| name.as_str() != RUMI)
                    .count()
                    >= 8
                {
                    ui.toast = "最多 8 个".into();
                    return;
                }
                ui.mounts.push(name.clone());
            } else if cwd.is_none() && context.is_none() {
                ui.toast = format!("{name} 已经挂着");
                return;
            }
            remember_place(ui, &name, cwd.as_deref(), context.as_deref());
            let _ = tx.try_send(ClientMsg::Mount {
                name: name.clone(),
                on: true,
                cwd: cwd.clone(),
                context: context.clone(),
            });
            if fresh {
                let dir = voice_dir(ui, &name, &copilot::cwd());
                warm_mounted(&name, &dir);
            } else if cwd.is_some() {
                ui.drop_voice = Some(name.clone());
                ui.rewarm = Some(name.clone());
            }
            let place = ui.places.get(&name).cloned().unwrap_or_default();
            ui.toast = mount_toast(&name, &place, fresh);
            if !local_agent(&name) {
                ui.toast = format!("{}，还没有 agents/{name}.md", ui.toast);
            }
        }
    }
}

pub(super) fn mount_toast(name: &str, place: &Place, fresh: bool) -> String {
    let mount = crate::agent::backends::Mount {
        owner: String::new(),
        cwd: place.cwd.clone(),
        context: place.context.clone(),
    };
    let note = crate::agent::backends::mounted_note("", name, &mount, fresh);
    let text = note.trim();
    if fresh {
        text.trim_start().to_string()
    } else {
        text.replacen("更新", "已更新", 1)
    }
}

#[allow(dead_code)] // 在线人数还没做，先不画。
pub(super) fn online_label(ui: &UiState) -> String {
    if ui.devices.len() > ui.peers.len() {
        format!("{} 端在线", ui.devices.len())
    } else {
        format!("{}人在线", ui.peers.len())
    }
}

pub(super) fn presence_hint(ui: &UiState, name: &str) -> String {
    let mine = name == ui.name;
    let seats: Vec<&Device> = ui.devices.iter().filter(|d| d.name == name).collect();
    if seats.is_empty() {
        return if mine {
            "自己".into()
        } else {
            "在线".into()
        };
    }
    let body = seats
        .iter()
        .map(|d| {
            let label = crate::client::device::presence_label(d.kind, &d.device);
            let with_roles = if d.roles.is_empty() {
                label
            } else {
                format!("{label} [{}]", d.roles.join(","))
            };
            let mut status = Vec::new();
            if let Some(deployment) = &d.deployment {
                status.push(deployment.summary());
            } else if !d.sha.is_empty() {
                status.push(format!("sha {}", d.sha));
            }
            if !d.update_state.is_empty() && d.update_state != "idle" {
                status.push(format!("状态 {}", d.update_state));
            }
            if !d.update_error.is_empty() {
                status.push(format!("失败 {}", d.update_error));
            }
            if status.is_empty() {
                with_roles
            } else {
                format!("{with_roles} · {}", status.join(" · "))
            }
        })
        .collect::<Vec<_>>()
        .join("、");
    if mine {
        format!("自己 · {body}")
    } else {
        body
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[test]
    fn name_roundtrip_and_sanitize() {
        assert_eq!(sanitize_name("奇犽的 Mac"), "奇犽的Mac");
        assert_eq!(sanitize_name("a/b"), "ab");
        assert_eq!(sanitize_name("   "), "local");
        let dir = std::env::temp_dir().join(format!("rumi-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("RUMI_CONFIG_DIR", &dir);
        save_name("ada");
        assert_eq!(saved_name().as_deref(), Some("ada"));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::remove_var("RUMI_CONFIG_DIR");
    }

    #[test]
    fn presence_hint_labels_phone_and_desktop() {
        let mut ui = sample();
        assert_eq!(presence_hint(&ui, "bob"), "在线");
        ui.devices = vec![
            Device {
                name: "ada".into(),
                device: "MacBook".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
            Device {
                name: "ada".into(),
                device: "Pixel".into(),
                kind: ClientKind::Phone,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
        ];
        ui.peers = vec!["ada".into()];
        ui.name = "cara".into();
        assert_eq!(presence_hint(&ui, "ada"), "桌面 · MacBook、手机 · Pixel");
        assert_eq!(online_label(&ui), "2 端在线");
        let hits = peer_hits(&ui, "", 0, 0, true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].show, "@ada");
        assert_eq!(hits[0].hint, "桌面 · MacBook、手机 · Pixel");
    }

    #[test]
    fn deployment_presence_shows_lag_dirty_and_restart_instead_of_legacy_sha() {
        let mut ui = sample();
        let mut state = crate::protocol::DeploymentState::default();
        state.repository.behind = Some(2);
        state.repository.dirty = Some(true);
        state.release.sha = Some("abcdef1".into());
        state.processes.push(crate::protocol::ProcessState {
            role: "tui".into(),
            sha: "1234567".into(),
            ..Default::default()
        });
        ui.devices = vec![Device {
            name: "ada".into(),
            device: "desk".into(),
            sha: "legacy-sha".into(),
            deployment: Some(state),
            ..Default::default()
        }];
        assert_eq!(
            presence_hint(&ui, "ada"),
            "未知 · desk · 落后 2 · 脏 · 需重启 tui"
        );
    }

    #[test]
    fn presence_hint_shows_sha_and_update_failure() {
        let mut ui = sample();
        ui.devices = vec![Device {
            name: "ada".into(),
            device: "MacBook".into(),
            kind: ClientKind::Desktop,
            roles: vec!["rumi-dev".into()],
            sha: "abc123def456".into(),
            update_state: "failed".into(),
            update_error: "工作区不干净".into(),
            deployment: None,
        }];
        assert_eq!(
            presence_hint(&ui, "ada"),
            "桌面 · MacBook [rumi-dev] · sha abc123def456 · 状态 failed · 失败 工作区不干净"
        );
    }

    #[test]
    fn agent_command_mounts_and_at_routes() {
        give_duty("coder");
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        let mut inflight = None;
        handle_cmd(&mut ui, "/agent coder", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount {
                name,
                on,
                cwd,
                context,
            } => {
                assert_eq!(name, "coder");
                assert!(on);
                assert!(cwd.is_none());
                assert!(context.is_none());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ui.mounts, vec!["coder".to_string()]);
        assert_eq!(ui.toast, "挂上 coder");

        ui.input = "@code".into();
        ui.cursor = 5;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@coder ");

        ui.input = "@coder 看".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        let mut pos = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { ask, runner, .. } => {
                assert!(ask);
                assert_eq!(runner.as_deref(), Some("coder"));
            }
            other => panic!("{other:?}"),
        }

        handle_cmd(&mut ui, "/agent -coder", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount { name, on, .. } => {
                assert_eq!(name, "coder");
                assert!(!on);
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.mounts.is_empty());
        assert_eq!(ui.drop_voice.as_deref(), Some("coder"));
    }

    #[test]
    fn agent_without_a_name_lists_state_and_away_names_do_not_send() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        ui.backends = vec![
            Backend {
                name: "coder".into(),
                owner: "alice".into(),
                state: "ready".into(),
                cwd: String::new(),
                context: String::new(),
            },
            Backend {
                name: "vision".into(),
                owner: "bob".into(),
                state: "mounted".into(),
                cwd: String::new(),
                context: String::new(),
            },
        ];
        let mut inflight = None;
        handle_cmd(&mut ui, "/agent", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("coder 就绪"), "{}", ui.toast);
        assert!(ui.toast.contains("vision 已挂"), "{}", ui.toast);

        ui.input = "@vision 写".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut None,
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("已挂"), "{}", ui.toast);
    }

    #[test]
    fn agent_command_checks_paths_and_lists_without_the_role_body() {
        give_duty("max-restaurant");
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        let mut inflight = None;
        let root = std::env::temp_dir().join(format!(
            "rumi-ui-agent-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        let work = root.join("repo");
        let role = root.join("role.md");
        std::fs::create_dir_all(&work).unwrap();
        let secret = "SECRET_ROLE_BODY 不要出现在房间里";
        std::fs::write(&role, secret).unwrap();
        let arg = format!(
            "max-restaurant --cwd {} --context {}",
            work.display(),
            role.display()
        );
        handle_cmd(&mut ui, &format!("/agent {arg}"), Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount {
                name,
                on,
                cwd,
                context,
            } => {
                assert_eq!(name, "max-restaurant");
                assert!(on);
                assert_eq!(
                    cwd.as_deref(),
                    Some(crate::short_path(&std::fs::canonicalize(&work).unwrap()).as_str())
                );
                assert_eq!(
                    context.as_deref(),
                    Some(crate::short_path(&std::fs::canonicalize(&role).unwrap()).as_str())
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.toast.contains("挂上 max-restaurant"), "{}", ui.toast);
        assert!(ui.toast.contains("上下文"), "{}", ui.toast);
        assert!(!ui.toast.contains(secret), "{}", ui.toast);

        handle_cmd(
            &mut ui,
            "/agent max-restaurant --cwd /no/such/rumi-dir",
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("工作目录不存在"), "{}", ui.toast);
        assert!(!ui.toast.contains(secret));

        handle_cmd(
            &mut ui,
            &format!("/agent max-restaurant --context {}", work.display()),
            Some(&tx),
            &mut inflight,
        );
        assert!(ui.toast.contains("上下文不是文件"), "{}", ui.toast);

        handle_cmd(&mut ui, "/agent", Some(&tx), &mut inflight);
        assert!(ui.toast.contains("有上下文"), "{}", ui.toast);
        assert!(
            ui.toast.contains("repo") || ui.toast.contains(&work.display().to_string()),
            "{}",
            ui.toast
        );
        assert!(!ui.toast.contains(secret), "{}", ui.toast);
        let _ = std::fs::remove_dir_all(&root);
    }
}
