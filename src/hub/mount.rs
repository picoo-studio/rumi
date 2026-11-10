//! Hub mount responsibility.

use super::*;

impl Inner {
    pub(super) fn mount(
        &mut self,
        who: &str,
        raw: &str,
        on: bool,
        cwd: Option<String>,
        context: Option<String>,
    ) -> String {
        let owner = if self.has_runner_pair(who) {
            self.person_of(who)
        } else {
            who.to_string()
        };
        let name = raw.trim();
        if crate::protocol::is_rumi(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "rumi 随工作空间自动挂载".into(),
                },
            );
            return who.to_string();
        }
        if !on {
            let Some(mount) = self.mounts.get(name).cloned() else {
                return who.to_string();
            };
            if mount.owner != owner {
                self.send_to(
                    who,
                    &ServerMsg::Err {
                        message: "不是你挂的".into(),
                    },
                );
                return who.to_string();
            }
            self.mounts.remove(name);
            self.device_mounts.retain(|(agent, _, _), _| agent != name);
            self.ready.remove(name);
            save_mounts(&self.data, &self.mounts);
            self.cancel_runner(name);
            self.note(&format!("{name} 已卸下"));
            self.fanout(&self.presence(), None);
            return who.to_string();
        }
        if name == "copilot" || !valid_name(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: crate::agent::backends::AGENT_USAGE.into(),
                },
            );
            return who.to_string();
        }
        if let Some(mut mount) = self.mounts.get(name).cloned() {
            if mount.owner == owner {
                let mut local = mount.clone();
                crate::agent::backends::merge_place(&mut local, cwd.clone(), context.clone());
                let registered = self.register_device_mount(who, name, &local);
                if !crate::agent::backends::merge_place(&mut mount, cwd, context) {
                    if registered {
                        self.fanout(&self.presence(), None);
                    }
                    self.schedule();
                    return who.to_string();
                }
                let note = crate::agent::backends::mounted_note(who, name, &mount, false);
                self.mounts.insert(name.to_string(), mount);
                save_mounts(&self.data, &self.mounts);
                self.note(&note);
                self.fanout(&self.presence(), None);
                self.schedule();
                return who.to_string();
            }
        }
        if name == who || self.clients.contains_key(name) || self.mounts.contains_key(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "名字已被占用".into(),
                },
            );
            return who.to_string();
        }
        if self
            .mounts
            .iter()
            .filter(|(name, m)| name.as_str() != RUMI && m.owner == owner)
            .count()
            >= 8
        {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "最多 8 个".into(),
                },
            );
            return who.to_string();
        }
        let mount = crate::agent::backends::Mount {
            owner,
            cwd: cwd.unwrap_or_default(),
            context: context.unwrap_or_default(),
        };
        let note = crate::agent::backends::mounted_note(who, name, &mount, true);
        self.register_device_mount(who, name, &mount);
        self.mounts.insert(name.to_string(), mount);
        save_mounts(&self.data, &self.mounts);
        self.note(&note);
        self.fanout(&self.presence(), None);
        self.schedule();
        who.to_string()
    }

    pub(super) fn counts(&self, name: &str) -> bool {
        self.mounts.contains_key(name) && crate::agent::backends::duty(&self.data, name).is_some()
    }

    pub(super) fn owned_by(&self, who: &str) -> Vec<String> {
        let mut names: Vec<_> = self
            .mounts
            .iter()
            .filter(|(n, m)| {
                m.owner == who && crate::agent::backends::duty(&self.data, n).is_some()
            })
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        names
    }

    pub(super) fn drop_owned(&mut self, owner: &str) {
        let names: Vec<String> = self
            .mounts
            .iter()
            .filter(|(_, m)| m.owner == owner)
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            self.cancel_runner(&name);
            self.ready.remove(&name);
        }
    }

    pub(super) fn voice_ready(&mut self, who: &str, raw: &str, on: bool) -> String {
        let name = raw.trim();
        let Some(mount) = self.mounts.get(name).cloned() else {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "没有这个 agent".into(),
                },
            );
            return who.to_string();
        };
        if mount.owner != who
            && !(self.person_of(who) == mount.owner
                && self.seats.get(who).is_some_and(|seat| seat.agent))
        {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "不是你挂的".into(),
                },
            );
            return who.to_string();
        }
        let changed = if on {
            self.ready.insert(name.to_string())
        } else {
            self.ready.remove(name)
        };
        if changed {
            self.fanout(&self.presence(), None);
        }
        who.to_string()
    }

    pub(super) fn grant(&mut self, who: &str, name: &str, on: bool) -> String {
        if self.editor.as_deref() != Some(who) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "只有工作空间主人能授权".into(),
                },
            );
            return who.to_string();
        }
        if !valid_name(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "用法 /grant 名字".into(),
                },
            );
            return who.to_string();
        }
        if on {
            self.editors.insert(name.to_string());
            self.note(&format!("已授权 {name} 修改 rumi"));
        } else {
            self.editors.remove(name);
            self.note(&format!("已收回 {name} 的修改权限"));
        }
        save_editors(&self.data, &self.editors);
        who.to_string()
    }
}

pub(super) fn load_mounts(dir: &Path) -> HashMap<String, crate::agent::backends::Mount> {
    crate::agent::backends::load(dir)
}

pub(super) fn save_mounts(dir: &Path, mounts: &HashMap<String, crate::agent::backends::Mount>) {
    crate::agent::backends::save(dir, mounts);
}

pub(super) fn load_editors(dir: &Path) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(dir.join("editors.json")) else {
        return HashSet::new();
    };
    serde_json::from_str::<Vec<String>>(&text)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| valid_name(n))
        .collect()
}

pub(super) fn save_editors(dir: &Path, editors: &HashSet<String>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut names: Vec<_> = editors.iter().cloned().collect();
    names.sort();
    let Ok(bytes) = serde_json::to_vec(&names) else {
        return;
    };
    let _ = std::fs::write(dir.join("editors.json"), bytes);
}
