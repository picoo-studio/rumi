//! Hub clear responsibility.

use super::*;

impl Inner {
    /// 清空当前这列。不写终态，避免清完又留下一行。不改 log/chat。
    pub(super) fn clear(&mut self, name: &str, to: Option<String>) -> String {
        if let Some(peer) = to {
            let peer = peer.trim().to_string();
            if peer.is_empty() || peer == name || !valid_name(&peer) {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "用法 /clear".into(),
                    },
                );
                return name.to_string();
            }
            self.dms.remove(&pair(name, &peer));
            self.clear_context(&pair(name, &peer));
            self.drop_cleared_jobs(Scope::Dm, name, &peer);
            self.save();
            self.fanout(
                &ServerMsg::Cleared {
                    scope: Scope::Dm,
                    a: name.to_string(),
                    b: peer,
                },
                None,
            );
            return name.to_string();
        }
        self.route_epoch = self.route_epoch.wrapping_add(1);
        self.room.clear();
        let managed: HashSet<_> = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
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
        self.compacting.retain(|_, pending| pending.key != key);
    }

    pub(super) fn start_compact(&mut self, name: &str, to: Option<String>) -> Result<(), String> {
        if !self.seats.get(name).is_some_and(|seat| seat.agent) {
            return Err("这台没有模型执行能力，不能压缩".into());
        }
        let key = match to {
            Some(peer) => {
                let peer = peer.trim();
                if peer == name || !valid_name(peer) {
                    return Err("用法 /compact".into());
                }
                pair(name, peer)
            }
            None => String::new(),
        };
        if self.compacting.values().any(|pending| pending.key == key) {
            return Err("这列正在压缩".into());
        }
        let log = if key.is_empty() {
            Some(&self.room)
        } else {
            self.dms.get(&key)
        };
        let previous = self.contexts.get(&key).cloned().unwrap_or_default();
        let mut covered = HashSet::new();
        let mut lines = Vec::new();
        let mut ids = HashSet::new();
        for hist in log.into_iter().flatten() {
            let Some(id) = crate::agent::compact::key(hist) else {
                continue;
            };
            if !previous.covered.contains(&id) {
                if let Some(line) = hist_line(hist) {
                    lines.push(line);
                }
                if let Hist::Prog { job_id, .. } = hist {
                    ids.insert(job_id.clone());
                }
            }
            covered.insert(id);
        }
        if lines.is_empty() && ids.is_empty() && previous.summary.is_empty() {
            return Err("这列没有需要压缩的上下文".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let scope = if key.is_empty() { "room" } else { "dm" };
        let by_id: HashMap<_, _> = rows
            .iter()
            .filter(|row| row.scope == scope)
            .map(|row| (row.id.as_str(), row))
            .collect();
        for id in ids.clone() {
            let mut cursor = id.as_str();
            let mut seen = HashSet::new();
            while let Some(row) = by_id.get(cursor) {
                if row.parent.is_empty() || !seen.insert(cursor) {
                    break;
                }
                if !by_id.contains_key(row.parent.as_str()) {
                    break;
                }
                ids.insert(row.parent.clone());
                cursor = &row.parent;
            }
        }
        let tasks: Vec<_> = rows
            .into_iter()
            .filter(|row| ids.contains(&row.id))
            .map(|row| {
                serde_json::json!({
                    "id": row.id, "parent": row.parent, "from": row.from,
                    "runner": row.runner, "task": row.task, "status": row.phase,
                    "result": row.result, "kind": row.kind,
                })
            })
            .collect();
        let prompt =
            crate::agent::compact::prompt(&previous.summary, &lines, &serde_json::json!(tasks))?;
        let id = nid();
        // Register before delivery: a failed socket may synchronously drop its pending work.
        self.compacting.insert(
            id.clone(),
            CompactPending {
                owner: name.to_string(),
                key,
                covered,
            },
        );
        self.send_to(name, &ServerMsg::Compact { id, prompt });
        Ok(())
    }

    pub(super) fn finish_compact(
        &mut self,
        name: &str,
        id: &str,
        summary: String,
        error: String,
    ) -> Result<(), String> {
        let Some(pending) = self.compacting.get(id) else {
            return Err("压缩请求已失效，旧上下文未改".into());
        };
        if pending.owner != name {
            return Err("不能提交别人的压缩结果".into());
        }
        let pending = self.compacting.remove(id).unwrap();
        if !error.is_empty() {
            return Err(format!("压缩失败，旧上下文未改：{error}"));
        }
        let chars = summary.chars().count();
        let previous = self.contexts.insert(
            pending.key.clone(),
            crate::agent::compact::Context {
                summary,
                covered: pending.covered,
            },
        );
        if let Err(e) = self.try_save() {
            match previous {
                Some(context) => {
                    self.contexts.insert(pending.key, context);
                }
                None => {
                    self.contexts.remove(&pending.key);
                }
            }
            return Err(format!("压缩保存失败，旧上下文未改：{e}"));
        }
        self.send_to(name, &ServerMsg::Compacted { chars });
        Ok(())
    }

    pub(super) fn drop_cleared_jobs(&mut self, scope: Scope, a: &str, b: &str) {
        if scope == Scope::Room {
            for pending in crate::jobs::pending_tasks(&self.data, None) {
                if pending.kind != "managed_task" {
                    crate::jobs::persist_meta(
                        &self.data,
                        &pending.id,
                        "",
                        "",
                        "cleared",
                        "",
                        "",
                        now_ms(),
                        "",
                        0,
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
            .filter(|(_, job)| job.host == host)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, "断线取消".into());
        }
    }

    /// 断线：删掉这个 runner 的 inflight 和排队，并给房间/私信一个终态。不踢别人。

    pub(super) fn cancel_runner(&mut self, name: &str) {
        let mut ids: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.runner == name)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, "断线取消".into());
        }
    }

    pub(super) fn drop_queued(&mut self, runner: &str) {
        let ids: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.runner == runner && j.life == Life::Queued)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, STOPPED.into());
        }
    }
}
