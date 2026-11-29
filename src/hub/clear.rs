//! Hub clear responsibility.

use super::*;
use std::path::{Path, PathBuf};

fn checkpoint_archive_dir(data: &Path) -> PathBuf {
    data.join("memory").join("checkpoints-archive")
}

fn archive_session_checkpoint(data: &Path, history_key: &str) -> Result<Option<PathBuf>, String> {
    let active = crate::agent::rig_memory::checkpoint_path(
        &crate::agent::rig_memory::checkpoint_dir(data),
        history_key,
    );
    if !active.exists() {
        return Ok(None);
    }
    let archive_dir = checkpoint_archive_dir(data);
    std::fs::create_dir_all(&archive_dir)
        .map_err(|error| format!("创建 checkpoint 归档目录失败：{error}"))?;
    let key = crate::agent::rig_memory::sanitize_key(history_key);
    let ts = now_ms();
    for suffix in 0..1024_u32 {
        let name = if suffix == 0 {
            format!("{ts}-{key}.json")
        } else {
            format!("{ts}-{key}-{suffix}.json")
        };
        let archived = archive_dir.join(name);
        if archived.exists() {
            continue;
        }
        std::fs::rename(&active, &archived)
            .map_err(|error| format!("归档 checkpoint 失败：{error}"))?;
        return Ok(Some(archived));
    }
    Err("归档 checkpoint 失败：归档文件名冲突过多".into())
}

impl Inner {
    /// 清空当前这列。不写终态，避免清完又留下一行。不改 log/chat。
    pub(super) fn clear(&mut self, name: &str, to: Option<String>) -> String {
        let who = self.person_of(name);
        if let Some(peer) = to {
            let peer = peer.trim().to_string();
            if peer.is_empty() || peer == who || !valid_name(&peer) {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "用法 /clear".into(),
                    },
                );
                return name.to_string();
            }
            let session_key =
                crate::agent::rig_memory::history_key(Scope::Dm, &who, Some(&peer), RUMI);
            self.dms.remove(&pair(&who, &peer));
            self.clear_context(&pair(&who, &peer));
            self.drop_cleared_jobs(Scope::Dm, &who, &peer);
            crate::agent::tool_auth::clear_session(&session_key);
            if let Err(error) = archive_session_checkpoint(&self.data, &session_key) {
                crate::log_err(&self.data, &error);
            }
            self.pending_tool_auth.remove(&who);
            self.save();
            self.fanout(
                &ServerMsg::Cleared {
                    scope: Scope::Dm,
                    a: who,
                    b: peer,
                },
                None,
            );
            return name.to_string();
        }
        self.room.clear();
        let managed: HashSet<_> = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        )
        .into_iter()
        .filter(|row| row.kind == "managed_task")
        .map(|row| row.id)
        .collect();
        self.reviews.retain(|id, _| managed.contains(id));
        self.clear_context("");
        self.drop_cleared_jobs(Scope::Room, "", "");
        crate::agent::tool_auth::clear_session("room");
        if let Err(error) = archive_session_checkpoint(&self.data, "room") {
            crate::log_err(&self.data, &error);
        }
        self.pending_tool_auth.remove(&who);
        self.save();
        self.fanout(
            &ServerMsg::Cleared {
                scope: Scope::Room,
                a: String::new(),
                b: String::new(),
            },
            None,
        );
        name.to_string()
    }

    pub(super) fn clear_context(&mut self, key: &str) {
        self.contexts.remove(key);
    }

    pub(super) fn drop_cleared_jobs(&mut self, scope: Scope, a: &str, b: &str) {
        if scope == Scope::Room {
            for pending in crate::dispatch_log::pending_tasks(&self.data, None) {
                if pending.kind != "managed_task" {
                    crate::dispatch_log::persist_meta(
                        &self.data,
                        &pending.id,
                        "",
                        "",
                        "cleared",
                        "",
                        "",
                        now_ms(),
                        "",
                        "",
                        "",
                        "",
                    );
                }
            }
        }
        let ids: Vec<(String, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| !job.managed && job_matches_clear(job, scope, a, b))
            .map(|(id, job)| (id.clone(), job.runner.clone()))
            .collect();
        let mut runners = Vec::new();
        for (id, runner) in ids {
            self.remember_job(&id, "cleared", "");
            self.jobs.remove(&id);
            if !runners.contains(&runner) {
                runners.push(runner);
            }
        }
        for runner in runners {
            self.promote(&runner);
        }
        self.publish_tasks();
    }

    /// Jobs running on this socket only. Other devices of the same person keep theirs.

    pub(super) fn cancel_host(&mut self, host: &str) {
        let mut ids: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.host == host && job.life == Life::Inflight)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.end_disconnected(&job);
        }
    }

    /// Disconnect pauses running work; queued work remains durable.

    pub(super) fn cancel_runner(&mut self, name: &str) {
        let mut ids: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.runner == name && job.life == Life::Inflight)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.end_disconnected(&job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::rig_memory::{checkpoint_dir, checkpoint_path, save_checkpoint, Checkpoint};
    use rumi_core::protocol::Hist;
    use std::collections::{HashMap, VecDeque};

    fn msg(id: &str, scope: Scope, from: &str, to: Option<&str>, text: &str, ts: u64) -> Hist {
        Hist::Msg {
            id: id.into(),
            scope,
            from: from.into(),
            to: to.map(str::to_string),
            text: text.into(),
            ts,
        }
    }

    fn checkpoint(key: &str, covered_id: &str, summary: &str, ts: u64) -> Checkpoint {
        Checkpoint {
            version: 1,
            history_key: key.into(),
            covered_id: covered_id.into(),
            covered_ts: ts,
            summary: summary.into(),
            updated_at_ms: ts,
        }
    }

    fn read_hist(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).expect("read hist")).expect("parse hist")
    }

    #[tokio::test]
    async fn clear_room_clears_room_hist_and_archives_only_room_checkpoint() {
        crate::agent::tool_auth::clear_all();
        let data = crate::test_util::scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .expect("start hub");
        let dm_key = pair("fiction-a", "fiction-b");
        let dm_history_key =
            crate::agent::rig_memory::history_key(Scope::Dm, "fiction-a", Some("fiction-b"), RUMI);
        {
            let mut inner = hub.inner.lock().await;
            inner.room = VecDeque::from([msg("r1", Scope::Room, "fiction-host", None, "room", 1)]);
            inner.dms.insert(
                dm_key.clone(),
                VecDeque::from([msg(
                    "d1",
                    Scope::Dm,
                    "fiction-a",
                    Some("fiction-b"),
                    "dm",
                    2,
                )]),
            );
            inner.contexts.insert(
                "".into(),
                Context {
                    summary: "room summary".into(),
                    covered: std::collections::HashSet::from(["r1".to_string()]),
                },
            );
            inner.contexts.insert(
                dm_key.clone(),
                Context {
                    summary: "dm summary".into(),
                    covered: std::collections::HashSet::from(["d1".to_string()]),
                },
            );
            inner.pending_tool_auth.insert(
                "fiction-host".into(),
                PendingToolAuth {
                    tool_name: "fiction_tool".into(),
                    reply: None,
                },
            );
            inner.save();
            let ckpt_dir = checkpoint_dir(&data);
            save_checkpoint(&ckpt_dir, &checkpoint("room", "r1", "room checkpoint", 10))
                .expect("save room checkpoint");
            save_checkpoint(
                &ckpt_dir,
                &checkpoint(&dm_history_key, "d1", "dm checkpoint", 11),
            )
            .expect("save dm checkpoint");
            crate::agent::tool_auth::remember(
                "room",
                "rumi_aide",
                crate::agent::tool_auth::SessionDecision::Allow,
            );
            crate::agent::tool_auth::remember(
                &dm_history_key,
                "rumi_aide",
                crate::agent::tool_auth::SessionDecision::Allow,
            );
            inner.clear("fiction-host", None);
        }

        assert!(crate::agent::tool_auth::decision("room", "rumi_aide").is_none());
        assert_eq!(
            crate::agent::tool_auth::decision(&dm_history_key, "rumi_aide"),
            Some(crate::agent::tool_auth::SessionDecision::Allow)
        );
        let room_ckpt = checkpoint_path(&checkpoint_dir(&data), "room");
        let dm_ckpt = checkpoint_path(&checkpoint_dir(&data), &dm_history_key);
        assert!(!room_ckpt.exists(), "room checkpoint should be archived");
        assert!(dm_ckpt.exists(), "unrelated dm checkpoint must remain");
        let archived: Vec<_> = std::fs::read_dir(checkpoint_archive_dir(&data))
            .expect("read checkpoint archive")
            .filter_map(|entry| entry.ok().map(|item| item.path()))
            .collect();
        assert_eq!(archived.len(), 1);
        assert!(archived[0]
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains("-room.json")));

        let disk = read_hist(&data.join("hist.json"));
        assert_eq!(
            disk.get("room")
                .and_then(serde_json::Value::as_array)
                .map(std::vec::Vec::len),
            Some(0)
        );
        let dm_logs = disk
            .get("dms")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(dm_logs.len(), 1);
        let contexts: HashMap<String, serde_json::Value> = disk
            .get("contexts")
            .and_then(serde_json::Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        assert!(!contexts.contains_key(""));
        assert!(contexts.contains_key(&dm_key));
        assert!(!hub
            .inner
            .lock()
            .await
            .pending_tool_auth
            .contains_key("fiction-host"));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
        crate::agent::tool_auth::clear_all();
    }

    #[tokio::test]
    async fn clear_dm_clears_target_dm_hist_and_archives_only_target_dm_checkpoint() {
        crate::agent::tool_auth::clear_all();
        let data = crate::test_util::scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .expect("start hub");
        let target_dm_key = pair("fiction-a", "fiction-b");
        let other_dm_key = pair("fiction-a", "fiction-c");
        let target_history_key =
            crate::agent::rig_memory::history_key(Scope::Dm, "fiction-a", Some("fiction-b"), RUMI);
        let other_history_key =
            crate::agent::rig_memory::history_key(Scope::Dm, "fiction-a", Some("fiction-c"), RUMI);
        {
            let mut inner = hub.inner.lock().await;
            inner.room = VecDeque::from([msg("r1", Scope::Room, "fiction-host", None, "room", 1)]);
            inner.dms.insert(
                target_dm_key.clone(),
                VecDeque::from([msg(
                    "d1",
                    Scope::Dm,
                    "fiction-a",
                    Some("fiction-b"),
                    "target",
                    2,
                )]),
            );
            inner.dms.insert(
                other_dm_key.clone(),
                VecDeque::from([msg(
                    "d2",
                    Scope::Dm,
                    "fiction-a",
                    Some("fiction-c"),
                    "other",
                    3,
                )]),
            );
            inner.contexts.insert(
                target_dm_key.clone(),
                Context {
                    summary: "target summary".into(),
                    covered: std::collections::HashSet::from(["d1".to_string()]),
                },
            );
            inner.contexts.insert(
                other_dm_key.clone(),
                Context {
                    summary: "other summary".into(),
                    covered: std::collections::HashSet::from(["d2".to_string()]),
                },
            );
            inner.contexts.insert(
                "".into(),
                Context {
                    summary: "room summary".into(),
                    covered: std::collections::HashSet::from(["r1".to_string()]),
                },
            );
            inner.pending_tool_auth.insert(
                "fiction-a".into(),
                PendingToolAuth {
                    tool_name: "fiction_tool".into(),
                    reply: None,
                },
            );
            inner.save();
            let ckpt_dir = checkpoint_dir(&data);
            save_checkpoint(&ckpt_dir, &checkpoint("room", "r1", "room checkpoint", 10))
                .expect("save room checkpoint");
            save_checkpoint(
                &ckpt_dir,
                &checkpoint(&target_history_key, "d1", "target checkpoint", 11),
            )
            .expect("save target checkpoint");
            save_checkpoint(
                &ckpt_dir,
                &checkpoint(&other_history_key, "d2", "other checkpoint", 12),
            )
            .expect("save other checkpoint");
            crate::agent::tool_auth::remember(
                "room",
                "rumi_aide",
                crate::agent::tool_auth::SessionDecision::Allow,
            );
            crate::agent::tool_auth::remember(
                &target_history_key,
                "rumi_aide",
                crate::agent::tool_auth::SessionDecision::Allow,
            );
            crate::agent::tool_auth::remember(
                &other_history_key,
                "rumi_aide",
                crate::agent::tool_auth::SessionDecision::Allow,
            );
            inner.clear("fiction-a", Some("fiction-b".into()));
        }

        assert_eq!(
            crate::agent::tool_auth::decision("room", "rumi_aide"),
            Some(crate::agent::tool_auth::SessionDecision::Allow)
        );
        assert!(crate::agent::tool_auth::decision(&target_history_key, "rumi_aide").is_none());
        assert_eq!(
            crate::agent::tool_auth::decision(&other_history_key, "rumi_aide"),
            Some(crate::agent::tool_auth::SessionDecision::Allow)
        );
        let ckpt_dir = checkpoint_dir(&data);
        assert!(
            checkpoint_path(&ckpt_dir, "room").exists(),
            "room checkpoint should remain"
        );
        assert!(
            !checkpoint_path(&ckpt_dir, &target_history_key).exists(),
            "target dm checkpoint should be archived"
        );
        assert!(
            checkpoint_path(&ckpt_dir, &other_history_key).exists(),
            "other dm checkpoint should remain"
        );
        let archived: Vec<_> = std::fs::read_dir(checkpoint_archive_dir(&data))
            .expect("read checkpoint archive")
            .filter_map(|entry| entry.ok().map(|item| item.path()))
            .collect();
        assert_eq!(archived.len(), 1);
        assert!(archived[0]
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(&format!(
                "-{}.json",
                crate::agent::rig_memory::sanitize_key(&target_history_key)
            ))));

        let disk = read_hist(&data.join("hist.json"));
        let dm_logs = disk
            .get("dms")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(dm_logs.len(), 1, "only unrelated dm log should remain");
        assert!(
            dm_logs.iter().any(|entry| {
                let a = entry.get("a").and_then(serde_json::Value::as_str);
                let b = entry.get("b").and_then(serde_json::Value::as_str);
                matches!(
                    (a, b),
                    (Some("fiction-a"), Some("fiction-c")) | (Some("fiction-c"), Some("fiction-a"))
                )
            }),
            "unrelated dm log should remain after clear"
        );
        assert_eq!(
            disk.get("room")
                .and_then(serde_json::Value::as_array)
                .map(std::vec::Vec::len),
            Some(1)
        );
        let contexts = disk
            .get("contexts")
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        assert!(!contexts.contains_key(&target_dm_key));
        assert!(contexts.contains_key(&other_dm_key));
        assert!(contexts.contains_key(""));
        assert!(!hub
            .inner
            .lock()
            .await
            .pending_tool_auth
            .contains_key("fiction-a"));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
        crate::agent::tool_auth::clear_all();
    }

    #[tokio::test]
    async fn clear_dm_from_extra_seat_uses_person_identity() {
        let data = crate::test_util::scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .expect("start hub");
        let extra = "/fiction-a/mac/s1";
        let dm_key = pair("fiction-a", "fiction-b");
        {
            let mut inner = hub.inner.lock().await;
            inner.seats.insert(
                extra.into(),
                Seat {
                    person: "fiction-a".into(),
                    device: "mac".into(),
                    kind: ClientKind::Desktop,
                    sha: String::new(),
                    update_state: String::new(),
                    update_error: String::new(),
                    deployment: None,
                    agent: false,
                    editor: false,
                    gen: 1,
                    session: "s1".into(),
                },
            );
            inner.dms.insert(
                dm_key.clone(),
                VecDeque::from([msg(
                    "d1",
                    Scope::Dm,
                    "fiction-a",
                    Some("fiction-b"),
                    "target",
                    2,
                )]),
            );
            inner.contexts.insert(
                dm_key.clone(),
                Context {
                    summary: "target summary".into(),
                    covered: std::collections::HashSet::from(["d1".to_string()]),
                },
            );
            inner.pending_tool_auth.insert(
                "fiction-a".into(),
                PendingToolAuth {
                    tool_name: "fiction_tool".into(),
                    reply: None,
                },
            );
            inner.clear(extra, Some("fiction-b".into()));
        }
        let inner = hub.inner.lock().await;
        assert!(!inner.dms.contains_key(&dm_key));
        assert!(!inner.contexts.contains_key(&dm_key));
        assert!(!inner.pending_tool_auth.contains_key("fiction-a"));
        drop(inner);
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
    }
}
