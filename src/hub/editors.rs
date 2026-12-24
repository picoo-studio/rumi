//! Hub edit grants: who may trigger @rumi edits.

use super::*;

impl Inner {
    pub(super) fn edit_granted(&self, requester: &str, runner: &str) -> bool {
        rumi_core::protocol::is_rumi(runner) && self.editors.contains(requester)
    }

    #[cfg(test)]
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
