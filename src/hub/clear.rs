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
    fn clear_dm_history(&mut self, who: &str, peer: &str) {
        let key = pair(who, peer);
        let session_key = crate::agent::rig_memory::history_key(Scope::Dm, who, Some(peer), RUMI);
        self.dms.remove(&key);
        self.clear_context(&key);
        self.drop_cleared_jobs(Scope::Dm, who, peer);
        if let Err(error) = archive_session_checkpoint(&self.data, &session_key) {
            crate::log_err(&self.data, &error);
        }
        for (_, receipt) in self.chat_receipts.values_mut() {
            if matches!(receipt, Some(Hist::Msg { scope: Scope::Dm, from, to: Some(to), .. })
                if (from == who && to == peer) || (from == peer && to == who))
            {
                *receipt = None;
            }
        }
    }

    /// 清空房间及发起人的 Rumi 私聊，或清空指定私聊。不改 log/chat。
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
            self.clear_dm_history(&who, &peer);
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
        self.pending_room_mentions.clear();
        self.pending_executor_actions.clear();
        self.clear_dm_history(&who, RUMI);
        // 旧版派发通知以 Hist::Sys 写进私聊日志，显示端回放时升进房间列；
        // 清房间连同这些系统行一起摘掉，否则下次重连又冒回来。私聊里的人话不动。
        self.dms.retain(|key, log| {
            let mut parts = key.split('\0');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            if a != who && b != who {
                return true;
            }
            log.retain(|item| !matches!(item, Hist::Sys { .. }));
            !log.is_empty()
        });
        for (_, receipt) in self.chat_receipts.values_mut() {
            if matches!(
                receipt,
                Some(Hist::Msg {
                    scope: Scope::Room,
                    ..
                })
            ) {
                *receipt = None;
            }
        }
        let managed: HashSet<_> = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        )
        .into_iter()
        .filter(|row| row.kind == "managed_task")
        .map(|row| row.id)
        .collect();
        self.legacy_review_receipts
            .retain(|id, _| managed.contains(id));
        self.clear_context("");
        self.drop_cleared_jobs(Scope::Room, "", "");
        if let Err(error) = archive_session_checkpoint(&self.data, "room") {
            crate::log_err(&self.data, &error);
        }
        self.save();
        self.send_person(
            &who,
            &ServerMsg::Cleared {
                scope: Scope::Dm,
                a: who.clone(),
                b: RUMI.into(),
            },
        );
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
            for pending in crate::ledger::pending_tasks(&self.data, None) {
                if pending.kind != "managed_task" {
                    crate::ledger::persist_meta(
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
