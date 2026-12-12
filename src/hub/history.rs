//! Hub history responsibility.

use super::*;
use std::io::BufRead;

pub(super) type LegacyReviewReceipts = HashMap<String, serde_json::Value>;

impl Inner {
    /// 按来源定会话记录的 tag：已配置的 bot 发的话算 bot 间通知，人留空。
    /// 不能按 agent 席位判：TUI 自己也是 agent 席位连上来的，那样人的话会被当成通知折起来。
    pub(super) fn source_tag(&self, who: &str) -> &'static str {
        if crate::agent::tools::bot::list_active_names(&self.data)
            .iter()
            .any(|bot| bot == who)
        {
            rumi_core::protocol::TAG_BOT
        } else {
            ""
        }
    }

    pub(super) fn send_person(&mut self, person: &str, msg: &ServerMsg) {
        let keys = self.keys_of(person);
        if keys.is_empty() {
            self.send_to(person, msg);
            return;
        }
        for key in keys {
            self.send_to(&key, msg);
        }
    }

    pub(super) fn push_room(&mut self, item: Hist) {
        crate::agent::archive::keep(&self.data, &item);
        self.room.push_back(item);
        trim(&mut self.room);
        self.save();
    }

    pub(super) fn push_dm(&mut self, a: &str, b: &str, item: Hist) {
        crate::agent::archive::keep(&self.data, &item);
        let key = pair(a, b);
        let log = self.dms.entry(key).or_default();
        log.push_back(item);
        trim(log);
        self.save();
    }

    pub(super) fn fanout(&mut self, msg: &ServerMsg, except: Option<&str>) {
        let mut dead = Vec::new();
        for (name, tx) in &self.clients {
            if except == Some(name.as_str()) {
                continue;
            }
            if let Some(why) = deliver(tx, msg) {
                if drop_peer_on_delivery_fail(msg) {
                    dead.push((name.clone(), why));
                }
            }
        }
        for (name, why) in dead {
            self.drop_peer(&name, Some(&why));
        }
    }

    pub(super) fn send_to(&mut self, name: &str, msg: &ServerMsg) {
        let Some(tx) = self.clients.get(name).cloned() else {
            return;
        };
        if let Some(why) = deliver(&tx, msg) {
            if drop_peer_on_delivery_fail(msg) {
                self.drop_peer(name, Some(&why));
            }
        }
    }

    pub(super) fn save(&self) {
        if let Err(e) = self.try_save() {
            crate::log_err(&self.data, &format!("历史保存失败：{e}"));
        }
    }

    pub(super) fn try_save(&self) -> std::io::Result<()> {
        let dms: Vec<DmLog> = self
            .dms
            .iter()
            .filter_map(|(key, log)| {
                if log.is_empty() {
                    return None;
                }
                let mut parts = key.split('\0');
                Some(DmLog {
                    a: parts.next()?.to_string(),
                    b: parts.next()?.to_string(),
                    log: log.clone(),
                })
            })
            .collect();
        let disk = Disk {
            room: self.room.clone(),
            dms,
            contexts: self.contexts.clone(),
            legacy_review_receipts: self.legacy_review_receipts.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&disk).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(&self.data)?;
        let tmp = self.data.join("hist.json.tmp");
        let path = self.data.join("hist.json");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)
    }

    /// Last 8 settled lines. Live status and mid-flight notes are not fed back.

    pub(super) fn transcript(&self, scope: Scope, asker: &str, runner: &str) -> Vec<Line> {
        let key = if scope == Scope::Room {
            String::new()
        } else {
            pair(asker, runner)
        };
        let empty = VecDeque::new();
        let log: &VecDeque<Hist> = if scope == Scope::Room {
            &self.room
        } else {
            self.dms.get(&pair(asker, runner)).unwrap_or(&empty)
        };
        let _ = key;
        log.iter()
            .rev()
            .filter_map(hist_line)
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

pub(super) fn hist_ts(h: &Hist) -> u64 {
    match h {
        Hist::Sys { ts, .. }
        | Hist::TaskMerged { ts, .. }
        | Hist::Msg { ts, .. }
        | Hist::Prog { ts, .. } => *ts,
    }
}

pub(super) fn trim(log: &mut VecDeque<Hist>) {
    while log.len() > HISTORY {
        log.pop_front();
    }
}

#[derive(Serialize, Deserialize)]

pub(super) struct Disk {
    #[serde(default)]
    pub(super) room: VecDeque<Hist>,
    #[serde(default)]
    pub(super) dms: Vec<DmLog>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) contexts: HashMap<String, Context>,
    // Preserve old receipts verbatim without replaying them as jobs.
    #[serde(rename = "reviews", default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) legacy_review_receipts: LegacyReviewReceipts,
}

#[derive(Serialize, Deserialize)]

pub(super) struct DmLog {
    pub(super) a: String,
    pub(super) b: String,
    #[serde(default)]
    pub(super) log: VecDeque<Hist>,
}

pub(super) type HistoryState = (
    VecDeque<Hist>,
    HashMap<String, VecDeque<Hist>>,
    HashMap<String, Context>,
    LegacyReviewReceipts,
);

pub(super) fn load_disk(dir: &Path) -> HistoryState {
    let path = dir.join("hist.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (
            VecDeque::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
    };
    if text.trim().is_empty() {
        return (
            VecDeque::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
    }
    let disk: Disk = match serde_json::from_str(&text) {
        Ok(disk) => disk,
        Err(_) => {
            let _ = std::fs::rename(&path, dir.join("hist.json.bak"));
            return (
                VecDeque::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
            );
        }
    };
    let mut room = disk.room;
    room.retain(settled_hist);
    trim(&mut room);
    normalize_tags(dir, room.iter_mut());
    let mut dms = HashMap::new();
    for mut item in disk.dms {
        item.a = super::util::person_hint(&item.a).to_string();
        item.b = super::util::person_hint(&item.b).to_string();
        if item.a.is_empty() || item.b.is_empty() || item.a == item.b {
            continue;
        }
        item.log.retain(settled_hist);
        trim(&mut item.log);
        dms.entry(pair(&item.a, &item.b))
            .or_insert_with(VecDeque::new)
            .extend(item.log);
    }
    for log in dms.values_mut() {
        trim(log);
        normalize_tags(dir, log.iter_mut());
    }
    (room, dms, disk.contexts, disk.legacy_review_receipts)
}

/// 修旧数据：`bot` 标记按当前 bot 名册重算（以前按 agent 席位判，人说的话被误标），
/// `assign` 标记要求指向真卡：卡号不是真卡的（旧行为写的是 job 号）就去掉标记。
fn normalize_tags<'a>(dir: &Path, items: impl Iterator<Item = &'a mut Hist>) {
    let bots = crate::agent::tools::bot::list_active_names(dir);
    for item in items {
        let Hist::Msg {
            from, tag, task_id, ..
        } = item
        else {
            continue;
        };
        if tag == rumi_core::protocol::TAG_BOT && !bots.iter().any(|bot| bot == from) {
            tag.clear();
        }
        if tag == rumi_core::protocol::TAG_ASSIGN {
            let card = crate::dispatch_log::task::load(dir, task_id);
            match card {
                Some(_) => {}
                // 卡号写成了 job 号：能找回真卡就更正，找不回就不挂标记。
                None => match crate::dispatch_log::task::owner(dir, task_id) {
                    Some(real) => *task_id = real,
                    None => {
                        tag.clear();
                        task_id.clear();
                    }
                },
            }
        }
    }
}

pub(super) fn fallback_room_from_chat(dir: &Path, limit: usize) -> Vec<Hist> {
    let path = dir.join("log/chat");
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut rows = std::collections::VecDeque::new();
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let mut parts = line.splitn(4, '\t');
        let ts = parts
            .next()
            .and_then(|x| x.parse::<u64>().ok())
            .unwrap_or_else(now_ms);
        let scope = parts.next().unwrap_or_default();
        let from = parts.next().unwrap_or_default();
        let text = parts.next().unwrap_or_default();
        if scope != "room" {
            continue;
        }
        rows.push_back(Hist::Msg {
            id: format!("chat-{ts}-{}", rows.len()),
            scope: Scope::Room,
            from: from.to_string(),
            to: None,
            text: unescape_chat(text),
            ts,
            tag: String::new(),
            task_id: String::new(),
        });
        while rows.len() > limit.max(1) {
            rows.pop_front();
        }
    }
    rows.into_iter().collect()
}

fn unescape_chat(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn drop_peer_on_delivery_fail(msg: &ServerMsg) -> bool {
    !matches!(
        msg,
        ServerMsg::Presence { .. } | ServerMsg::DevicePing { .. }
    )
}
