//! Hub history responsibility.

use super::*;
use std::io::BufRead;

pub(super) type LegacyReviewReceipts = HashMap<String, serde_json::Value>;

impl Inner {
    pub(super) fn send_task_notice(&mut self, notice: crate::notify::TaskNotice) {
        use crate::ledger::task::TaskStatus;

        let status = match notice.status {
            TaskStatus::Blocked if notice.awaiting_verification => "已交付，待补验",
            TaskStatus::Blocked => "遇到阻塞",
            TaskStatus::Paused => "已暂停",
            TaskStatus::Failed => "执行失败",
            TaskStatus::NotExecuted => "未执行",
            TaskStatus::Done => "已验收",
            _ => return,
        };
        let owner = super::util::person_hint(&notice.owner);
        let message = ServerMsg::Sys {
            text: format!("任务 {} {status}", notice.task_id),
            ts: notice.created_ms,
            tag: rumi_core::protocol::TAG_TASK_STATUS.into(),
            task_id: notice.task_id,
        };
        for key in self.keys_of(owner) {
            if self
                .seats
                .get(&key)
                .is_some_and(|seat| seat.kind == ClientKind::Desktop)
            {
                self.send_to(&key, &message);
            }
        }
    }

    pub(super) fn reject_chat(&mut self, name: &str, id: &str, message: String) {
        let reply = if id.starts_with("chat-v1-") {
            ServerMsg::ChatRejected {
                id: id.into(),
                message,
            }
        } else {
            ServerMsg::Err { message }
        };
        self.send_to(name, &reply);
    }

    pub(super) fn accept_chat(&mut self, item: Hist) -> std::io::Result<()> {
        let Hist::Msg { id, from, to, .. } = &item else {
            return Err(std::io::Error::other("收件回执需要聊天消息"));
        };
        let key = to.as_ref().map(|to| pair(from, to));
        let log = match &key {
            Some(key) => self.dms.entry(key.clone()).or_default(),
            None => &mut self.room,
        };
        let evicted = (log.len() >= HISTORY).then(|| log.pop_front()).flatten();
        log.push_back(item.clone());
        if let Err(error) = self.try_save() {
            let log = match &key {
                Some(key) => self.dms.get_mut(key).expect("chat log just inserted"),
                None => &mut self.room,
            };
            log.pop_back();
            if let Some(evicted) = evicted {
                log.push_front(evicted);
            }
            return Err(error);
        }
        crate::agent::archive::keep(&self.data, &item);
        if id.starts_with("chat-v1-") {
            self.chat_receipts
                .retain(|_, (at, _)| at.elapsed().as_secs() < 120);
            self.chat_receipts
                .insert(id.clone(), (std::time::Instant::now(), Some(item)));
        }
        Ok(())
    }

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

#[derive(Default, Serialize, Deserialize)]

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

#[cfg(test)]
pub(super) fn load_disk(dir: &Path) -> std::io::Result<HistoryState> {
    read_disk(dir).map(|disk| normalize_disk(dir, disk))
}

pub(super) fn load_for_startup(
    dir: &Path,
) -> std::io::Result<(HistoryState, crate::ledger::HistoryReplay)> {
    let mut replay = crate::ledger::HistoryReplay::capture(dir);
    let disk = read_disk(dir)?;
    // The ledger replays raw progress, including entries trimmed from the welcome history.
    replay.collect(
        disk.room
            .iter()
            .chain(disk.dms.iter().flat_map(|dm| &dm.log)),
    );
    Ok((normalize_disk(dir, disk), replay))
}

fn read_disk(dir: &Path) -> std::io::Result<Disk> {
    use crate::backups::{Batch, Kind};
    use std::io::{Error, ErrorKind};

    let path = dir.join("hist.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Disk::default()),
        Err(error) => {
            return Err(Error::new(
                error.kind(),
                format!("无法读取 hist.json：{error}"),
            ));
        }
    };
    if std::str::from_utf8(&bytes).is_ok_and(|text| text.trim().is_empty()) {
        return Ok(Disk::default());
    }
    match serde_json::from_slice(&bytes) {
        Ok(disk) => Ok(disk),
        Err(parse_error) => {
            let batch = Batch::new(dir, Kind::CorruptHistory)
                .and_then(|batch| {
                    batch.save("hist.json", &bytes)?;
                    Ok(batch)
                })
                .map_err(|error| {
                    Error::new(
                        error.kind(),
                        format!("hist.json 损坏且备份失败，已保留原文件：{error}"),
                    )
                })?;
            std::fs::remove_file(&path).map_err(|error| {
                Error::new(
                    error.kind(),
                    format!(
                        "无法移开损坏的 hist.json：{error}；备份：{}",
                        batch.path().display()
                    ),
                )
            })?;
            crate::log_err(
                dir,
                &format!(
                    "hist.json 无法解析（第 {} 行第 {} 列），原件已备份到 {}",
                    parse_error.line(),
                    parse_error.column(),
                    batch.path().display()
                ),
            );
            Ok(Disk::default())
        }
    }
}

fn normalize_disk(dir: &Path, disk: Disk) -> HistoryState {
    let mut room = disk.room;
    room.retain(settled_hist);
    trim(&mut room);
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
    }
    normalize_tags(dir, room.iter_mut().chain(dms.values_mut().flatten()));
    (room, dms, disk.contexts, disk.legacy_review_receipts)
}

/// 修旧数据：`bot` 标记按当前 bot 名册重算（以前按 agent 席位判，人说的话被误标），
/// `assign` 标记要求指向真卡：卡号不是真卡的（旧行为写的是 job 号）就去掉标记。
fn normalize_tags<'a>(dir: &Path, items: impl Iterator<Item = &'a mut Hist>) {
    let mut bots = None;
    let mut assignments = HashMap::new();
    for item in items {
        let Hist::Msg {
            from, tag, task_id, ..
        } = item
        else {
            continue;
        };
        if tag == rumi_core::protocol::TAG_BOT {
            let active = bots.get_or_insert_with(|| {
                crate::agent::tools::bot::list_active_names(dir)
                    .into_iter()
                    .collect::<HashSet<_>>()
            });
            if !active.contains(from.as_str()) {
                tag.clear();
            }
        }
        if tag == rumi_core::protocol::TAG_ASSIGN {
            let card = assignments.entry(task_id.clone()).or_insert_with(|| {
                if crate::ledger::task::load(dir, task_id).is_some() {
                    Some(task_id.clone())
                } else {
                    crate::ledger::task::owner(dir, task_id)
                }
            });
            match card {
                Some(real) if real != task_id => task_id.clone_from(real),
                Some(_) => {}
                None => {
                    tag.clear();
                    task_id.clear();
                }
            }
        }
    }
}

pub(super) fn fallback_room_from_chat(dir: &Path, limit: usize) -> Vec<Hist> {
    let path = dir.join("log/chat");
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    let mut rows = VecDeque::<(String, u64, usize)>::new();
    let mut line = String::new();
    while let Ok(1..) = reader.read_line(&mut line) {
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        let mut parts = line.splitn(3, '\t');
        let timestamp = parts.next().unwrap_or_default();
        if parts.next() != Some("room") {
            line.clear();
            continue;
        }
        let ts = timestamp.parse().unwrap_or_else(|_| now_ms());
        let slot = rows.len();
        let recycled = if slot == limit.max(1) {
            rows.pop_front().unwrap().0
        } else {
            String::new()
        };
        rows.push_back((std::mem::replace(&mut line, recycled), ts, slot));
        line.clear();
    }
    rows.into_iter()
        .map(|(line, ts, slot)| {
            let mut fields = line.splitn(4, '\t').skip(2);
            Hist::Msg {
                id: format!("chat-{ts}-{slot}"),
                scope: Scope::Room,
                from: fields.next().unwrap_or_default().to_string(),
                to: None,
                text: unescape_chat(fields.next().unwrap_or_default()),
                ts,
                tag: String::new(),
                task_id: String::new(),
            }
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_desktop(address: SocketAddr, name: &str) -> (TcpStream, ServerMsg) {
        let mut socket = TcpStream::connect(address).await.unwrap();
        rumi_core::wire::write_msg(
            &mut socket,
            &ClientMsg::Join {
                name: name.into(),
                token: "test-token".into(),
                agent: false,
                editor: false,
                silent: false,
                device: "test-desktop".into(),
                client_kind: ClientKind::Desktop,
                session: String::new(),
                aide_execution: false,
            },
        )
        .await
        .unwrap();
        let welcome = read_msg::<ServerMsg>(&mut socket).await.unwrap();
        assert!(matches!(welcome, ServerMsg::Ok { .. }));
        (socket, welcome)
    }

    #[tokio::test]
    async fn clear_removes_requesters_aide_dialogue_and_does_not_restore_room_archive() {
        let data = std::env::temp_dir().join(format!("rumi-clear-aide-{}", nid()));
        std::fs::create_dir(&data).unwrap();
        let msg = |from: &str, id: &str| Hist::Msg {
            id: id.into(),
            scope: Scope::Dm,
            from: from.into(),
            to: Some(RUMI.into()),
            text: "previous AIDE chat".into(),
            ts: 1,
            tag: rumi_core::protocol::TAG_AIDE_CHAT.into(),
            task_id: String::new(),
        };
        let disk = Disk {
            room: VecDeque::new(),
            dms: ["owner", "other"]
                .into_iter()
                .map(|from| DmLog {
                    a: from.into(),
                    b: RUMI.into(),
                    log: VecDeque::from([msg(from, from)]),
                })
                .collect(),
            contexts: HashMap::new(),
            legacy_review_receipts: HashMap::new(),
        };
        std::fs::write(data.join("hist.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
        std::fs::create_dir(data.join("log")).unwrap();
        std::fs::write(data.join("log/chat"), "1\troom\towner\tarchived room\n").unwrap();
        let hub = start_hub("127.0.0.1", 0, "test-token".into(), data.clone())
            .await
            .unwrap();
        let (mut owner, welcome) = test_desktop(hub.addr, "owner").await;
        let ServerMsg::Ok { chat_epoch, .. } = welcome else {
            unreachable!();
        };
        let id = format!("chat-v1-{chat_epoch}-before-clear");
        let message = ClientMsg::Say {
            text: "canonical room message".into(),
            ask: false,
            runner: None,
            id: id.clone(),
        };
        rumi_core::wire::write_msg(&mut owner, &message)
            .await
            .unwrap();
        rumi_core::wire::write_msg(&mut owner, &ClientMsg::Clear { to: None })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if matches!(
                    read_msg::<ServerMsg>(&mut owner).await.unwrap(),
                    ServerMsg::Cleared { scope: Scope::Dm, a, b } if a == "owner" && b == RUMI
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let (_, dms, _, _) = load_disk(&data).unwrap();
        assert!(!dms.contains_key(&pair("owner", RUMI)));
        assert!(dms.contains_key(&pair("other", RUMI)));
        rumi_core::wire::write_msg(&mut owner, &message)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if matches!(
                    read_msg::<ServerMsg>(&mut owner).await.unwrap(),
                    ServerMsg::ChatRejected { id: rejected, .. } if rejected == id
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let (_, welcome) = test_desktop(hub.addr, "owner").await;
        assert!(
            matches!(welcome, ServerMsg::Ok { room, dm, .. } if room.is_empty() && dm.is_empty())
        );
        assert!(std::fs::read_to_string(data.join("log/chat"))
            .unwrap()
            .contains("archived room"));
        drop(owner);
        hub.shutdown().await;
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn task_status_reaches_only_requesters_online_desktop_without_webhook() {
        use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
        use std::time::Duration;

        let data = std::env::temp_dir().join(format!("rumi-task-notice-{}", nid()));
        std::fs::create_dir(&data).unwrap();
        let hub = start_hub("127.0.0.1", 0, "test-token".into(), data.clone())
            .await
            .unwrap();
        let (mut owner, _) = test_desktop(hub.addr, "owner").await;
        let (other, _) = test_desktop(hub.addr, "other").await;
        let mut card = TaskRecord {
            id: nid(),
            source: TaskSource {
                from: "owner".into(),
                ..TaskSource::default()
            },
            status: TaskStatus::Running,
            ..TaskRecord::default()
        };
        task::save(&data, &card).unwrap();
        card.status = TaskStatus::Blocked;
        card.updated_ms = now_ms();
        task::save(&data, &card).unwrap();
        task::save(&data, &card).unwrap();
        let id = &card.id;
        let read_notice = move |mut socket: TcpStream| async move {
            loop {
                if let ServerMsg::Sys {
                    text, task_id, tag, ..
                } = read_msg::<ServerMsg>(&mut socket).await.unwrap()
                {
                    if tag == rumi_core::protocol::TAG_TASK_STATUS && task_id == *id {
                        return (socket, text);
                    }
                }
            }
        };
        let (socket, text) = tokio::time::timeout(Duration::from_secs(3), read_notice(owner))
            .await
            .unwrap();
        owner = socket;
        assert!(text.contains("遇到阻塞"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read_notice(other))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read_notice(owner))
                .await
                .is_err()
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn room_and_private_history_keep_only_active_bot_tags() {
        let dir = std::env::temp_dir().join(format!("rumi-history-{}", nid()));
        std::fs::create_dir_all(dir.join("log/bot")).unwrap();
        std::fs::write(
            dir.join("log/bot/bots.json"),
            r#"[{"bot":"live"},{"bot":"retired","archived":true}]"#,
        )
        .unwrap();
        let msgs = |scope: &str| {
            ["live", "retired", "human"].map(|name| {
                serde_json::json!({
                    "t": "msg", "id": name, "scope": scope, "from": name,
                    "text": "message", "ts": 1, "tag": rumi_core::protocol::TAG_BOT,
                })
            })
        };
        let history = serde_json::json!({
            "room": msgs("room"),
            "dms": [{"a":"owner", "b":"live", "log":msgs("dm")}],
        });
        std::fs::write(dir.join("hist.json"), history.to_string()).unwrap();

        let (room, dms, _, _) = load_disk(&dir).unwrap();
        for log in [&room, &dms[&pair("owner", "live")]] {
            let tags: Vec<_> = log
                .iter()
                .map(|item| match item {
                    Hist::Msg { tag, .. } => tag.as_str(),
                    _ => panic!("expected a chat message"),
                })
                .collect();
            assert_eq!(tags, [rumi_core::protocol::TAG_BOT, "", ""]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn room_and_private_history_repair_repeated_assignment_tags() {
        use rumi_core::protocol::TAG_ASSIGN;

        let dir = std::env::temp_dir().join(format!("rumi-history-{}", nid()));
        let tasks = dir.join("log/task");
        std::fs::create_dir_all(tasks.join("job")).unwrap();
        std::fs::write(tasks.join("card.json"), r#"{"id":"card"}"#).unwrap();
        std::fs::write(tasks.join("job/old-job"), "card").unwrap();
        let msgs = |scope: &str| {
            ["card", "old-job", "unknown"].map(|id| {
                serde_json::json!({
                    "t": "msg", "id": id, "scope": scope, "from": "owner",
                    "text": "assigned", "ts": 1, "tag": TAG_ASSIGN, "task_id": id,
                })
            })
        };
        let history = serde_json::json!({
            "room": msgs("room"),
            "dms": [{"a":"owner", "b":"runner", "log":msgs("dm")}],
        });
        std::fs::write(dir.join("hist.json"), history.to_string()).unwrap();

        let (room, dms, _, _) = load_disk(&dir).unwrap();
        for log in [&room, &dms[&pair("owner", "runner")]] {
            let tags: Vec<_> = log
                .iter()
                .map(|item| match item {
                    Hist::Msg { tag, task_id, .. } => (tag.as_str(), task_id.as_str()),
                    _ => panic!("expected a chat message"),
                })
                .collect();
            assert_eq!(tags, [(TAG_ASSIGN, "card"), (TAG_ASSIGN, "card"), ("", "")]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fallback_replays_only_the_room_tail_with_legacy_ids_and_escapes() {
        let dir = std::env::temp_dir().join(format!("rumi-history-{}", nid()));
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let path = dir.join("log/chat");
        std::fs::write(
            &path,
            b"1\troom\told\told\n2\tdm\tprivate\tignored\n3\troom\talice\ta\\tb\r\n4\troom\tbob\tlast",
        )
        .unwrap();
        let rows = fallback_room_from_chat(&dir, 2);
        let fields = |rows: Vec<Hist>| {
            rows.into_iter()
                .map(|row| match row {
                    Hist::Msg { id, from, text, .. } => (id, from, text),
                    _ => panic!("expected room message"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fields(rows),
            [
                ("chat-3-1".into(), "alice".into(), "a\tb".into()),
                ("chat-4-2".into(), "bob".into(), "last".into()),
            ]
        );
        std::fs::write(
            &path,
            b"1\troom\talice\tfirst\n\xff\n2\troom\tbob\tignored\n",
        )
        .unwrap();
        assert_eq!(
            fields(fallback_room_from_chat(&dir, 0)),
            [("chat-1-0".into(), "alice".into(), "first".into())]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_history_is_saved_per_incident_without_overwriting_previous_copy() {
        let dir = std::env::temp_dir().join(format!("rumi-history-{}", nid()));
        std::fs::create_dir(&dir).unwrap();
        let history = dir.join("hist.json");
        for bytes in [b"{bad".as_slice(), b"\xff".as_slice()] {
            std::fs::write(&history, bytes).unwrap();
            assert!(load_disk(&dir).unwrap().0.is_empty());
            assert!(!history.exists());
        }
        let mut copies: Vec<_> = std::fs::read_dir(dir.join("backups/history-corrupt"))
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path().join("hist.json")).unwrap())
            .collect();
        copies.sort();
        assert_eq!(copies, [b"{bad".to_vec(), b"\xff".to_vec()]);
        assert!(!dir.join("hist.json.bak").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_history_stays_in_place_when_backup_fails() {
        let dir = std::env::temp_dir().join(format!("rumi-history-{}", nid()));
        std::fs::create_dir(&dir).unwrap();
        let history = dir.join("hist.json");
        std::fs::write(&history, b"{bad").unwrap();
        std::fs::write(dir.join("backups"), b"occupied").unwrap();
        assert!(matches!(load_disk(&dir), Err(error) if error.to_string().contains("备份失败")));
        assert_eq!(std::fs::read(history).unwrap(), b"{bad");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
