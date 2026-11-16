//! Hub join responsibility.

use super::*;

impl Inner {
    pub(super) fn join(&mut self, tx: &Outbox, msg: ClientMsg) -> Result<(String, u64), String> {
        let ClientMsg::Join {
            name,
            token,
            agent,
            editor,
            silent,
            device,
            client_kind,
            session,
        } = msg
        else {
            return Err("先登录".into());
        };
        if !self.token.is_empty() && token != self.token {
            return Err("token 不对".into());
        }
        if silent {
            return self.join_silent(tx);
        }
        let name = name.trim().to_string();
        if name == RUMI {
            return Err("rumi 是系统角色".into());
        }
        if !valid_name(&name) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
        let device = crate::client::device::normalize_device(&device);
        let session = crate::client::device::normalize_session(&session);
        if !device.is_empty() {
            if let Some(key) = self.seat_key(&name, &device, &session) {
                if editor
                    && self.clients.contains_key(&key)
                    && self.seats.get(&key).is_some_and(|seat| seat.editor)
                {
                    return Err("同设备同名的 edit 会话已在线，请先关闭现有窗口".into());
                }
                return self.takeover(
                    tx,
                    &key,
                    &name,
                    &device,
                    &session,
                    client_kind,
                    agent,
                    editor,
                );
            }
        }
        // The name key is the dispatch address. A second device or a second
        // session only branches off when that key is already held. Reclaiming
        // a free name keeps mounts and assign pointed at the same person.
        // A different session does not replace the socket that is already live.
        if self.clients.contains_key(&name) || (device.is_empty() && self.live(&name)) {
            if device.is_empty() {
                return Err("名字已被占用".into());
            }
            return self.join_extra(tx, &name, &device, &session, client_kind, agent, editor);
        }
        self.join_primary(tx, &name, &device, &session, client_kind, agent, editor)
    }

    pub(super) fn seat_key(&self, person: &str, device: &str, session: &str) -> Option<String> {
        self.seats.iter().find_map(|(key, seat)| {
            (seat.person == person && seat.device == device && seat.session == session)
                .then(|| key.clone())
        })
    }

    pub(super) fn current_seat_key(&self, key: &str, gen: u64) -> Option<String> {
        if gen == 0 {
            return self.clients.contains_key(key).then(|| key.to_string());
        }
        if self.seats.get(key).is_some_and(|seat| seat.gen == gen) {
            return Some(key.to_string());
        }
        self.seats
            .iter()
            .find_map(|(key, seat)| (seat.gen == gen).then(|| key.clone()))
    }

    pub(super) fn next_gen(&mut self) -> u64 {
        self.seat_gen = self.seat_gen.wrapping_add(1).max(1);
        self.seat_gen
    }

    pub(super) fn join_primary(
        &mut self,
        tx: &Outbox,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.next_gen();
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(name.to_string(), tx.clone());
        if agent {
            self.agents.insert(name.to_string());
        }
        self.seats.insert(
            name.to_string(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, name, name, true, claimed)
    }

    /// Second live client of `name`. The name key stays with the first seat so
    /// dispatch and DMs keep their old address.

    pub(super) fn join_extra(
        &mut self,
        tx: &Outbox,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let key = if session.is_empty() {
            format!("/{name}/{device}")
        } else {
            format!("/{name}/{device}/{session}")
        };
        let gen = self.next_gen();
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(key.clone(), tx.clone());
        if agent {
            self.agents.insert(name.to_string());
        }
        self.seats.insert(
            key.clone(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, &key, name, true, claimed)
    }

    /// Same name and the same device label. Replace the socket. No new "进入".

    pub(super) fn takeover(
        &mut self,
        tx: &Outbox,
        key: &str,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.next_gen();
        // The old process will not finish its inflight. Cancel that socket's jobs
        // before the new one is greeted, or the reissued Say waits forever.
        if self.has_runner_pair(key) {
            self.requeue_runner_host(key);
        } else {
            self.cancel_host(key);
        }
        let other_agent = self
            .seats
            .iter()
            .any(|(k, s)| k != key && s.person == name && s.agent && self.clients.contains_key(k));
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(key.to_string(), tx.clone());
        if agent || other_agent {
            self.agents.insert(name.to_string());
        } else {
            self.agents.remove(name);
        }
        self.seats.insert(
            key.to_string(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, key, name, false, claimed)
    }

    /// `true` when some other person already owns the workspace.

    pub(super) fn claim_editor(&mut self, name: &str, editor: bool) -> bool {
        if !editor {
            return false;
        }
        // 多设备共享执行池：不同人各自的 edit 执行端都能领本设备的任务，不再互相挤占。
        // rumi 挂载归属只在无人持有、或挂载登记的主人回来时更新，避免谁先连上谁抢走。
        let take = match self.editor.as_deref() {
            None => true,
            Some(cur) => cur != name && self.mounts.get(RUMI).is_some_and(|m| m.owner == name),
        };
        if take {
            self.editor = Some(name.to_string());
            let mut mount = self.mounts.get(RUMI).cloned().unwrap_or_default();
            mount.owner = name.to_string();
            self.mounts.insert(RUMI.to_string(), mount);
            save_mounts(&self.data, &self.mounts);
        }
        self.editors.insert(name.to_string());
        save_editors(&self.data, &self.editors);
        false
    }

    pub(super) fn greet(
        &mut self,
        tx: &Outbox,
        key: &str,
        person: &str,
        _announce: bool,
        shadowed: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.seats.get(key).map(|s| s.gen).unwrap_or(0);
        if let Some(device) = self
            .seats
            .get(key)
            .filter(|seat| seat.agent)
            .map(|seat| seat.device.clone())
        {
            self.reconcile_running_task_liveness(Some(&device), now_ms());
        }
        self.deliver_ok(tx, key, person);
        self.fanout(&self.presence(), None);
        self.publish_tasks();
        self.schedule();
        if shadowed {
            self.send_to(
                key,
                &ServerMsg::Err {
                    message: "已有 rumi 工作空间".into(),
                },
            );
        }
        Ok((key.to_string(), gen))
    }

    pub(super) fn deliver_ok(&mut self, tx: &Outbox, key: &str, person: &str) {
        let mut dm = Vec::new();
        for (pair_key, log) in &self.dms {
            let mut parts = pair_key.split('\0');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            if a == person || b == person {
                dm.extend(log.iter().cloned());
            }
        }
        dm.sort_by_key(hist_ts);
        let owned = if key == person {
            self.owned_by(person)
        } else {
            Vec::new()
        };
        let mut room: Vec<_> = self.room.iter().cloned().collect();
        let mut jobs: Vec<_> = self.jobs.values().collect();
        jobs.sort_by_key(|job| job.seq);
        for job in jobs {
            if job.status.is_empty() || !job.review_of.is_empty() {
                continue;
            }
            let event = Hist::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase: Phase::Thinking,
                text: job.status.clone(),
                ts: now_ms(),
            };
            if job.scope == Scope::Room {
                room.push(event);
            } else if job.asker == person
                || shown_runner(job) == person
                || job.to.as_deref() == Some(person)
            {
                dm.push(event);
            }
        }
        let _ = deliver(
            tx,
            &ServerMsg::Ok {
                name: person.to_string(),
                active_jobs: Some(self.jobs.len()),
                peers: self.peers(),
                agents: self.agents(),
                room,
                dm,
                owned,
                devices: self.device_list(),
                backends: self.backend_rows(),
            },
        );
    }

    /// Token already checked. Not a peer. No enter line, no presence fanout.
    /// Device and kind are ignored: a dispatcher must not show up.

    pub(super) fn join_silent(&mut self, tx: &Outbox) -> Result<(String, u64), String> {
        let key = format!("~{}", nid());
        self.clients.insert(key.clone(), tx.clone());
        self.silent.insert(key.clone());
        let _ = deliver(
            tx,
            &ServerMsg::Ok {
                name: key.clone(),
                active_jobs: Some(self.jobs.len()),
                peers: self.peers(),
                agents: self.dispatch_agents(),
                room: self.room.iter().cloned().collect(),
                dm: vec![],
                owned: vec![],
                devices: self.device_list(),
                backends: self.backend_rows(),
            },
        );
        Ok((key, 0))
    }

    pub(super) fn leave(&mut self, name: &str, gen: u64, why: Option<&str>) {
        let Some(key) = self.current_seat_key(name, gen) else {
            return;
        };
        self.drop_peer(&key, why);
    }

    pub(super) fn drop_peer(&mut self, name: &str, why: Option<&str>) {
        self.draining_runners.remove(name);
        self.compacting.retain(|_, pending| pending.owner != name);
        let runner_pair = self.has_runner_pair(name);
        if runner_pair {
            self.requeue_runner_host(name);
        }
        let seat = self.seats.remove(name);
        let person = seat
            .as_ref()
            .map(|s| s.person.clone())
            .unwrap_or_else(|| name.to_string());
        let extra = seat.as_ref().is_some_and(|s| s.person != name);
        let silent = self.silent.remove(name);
        let present = self.clients.remove(name).is_some();
        self.task_subscribers.remove(name);
        self.cron_subscribers.remove(name);
        if silent {
            return;
        }
        let others = self.keys_of(&person);
        if !extra {
            let still_agent = others
                .iter()
                .any(|k| self.seats.get(k).is_some_and(|s| s.agent));
            if !still_agent {
                self.agents.remove(name);
            }
            if self.editor.as_deref() == Some(name)
                && !others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.editor))
            {
                self.editor = None;
            }
            // 断线取消该 runner 的 Job。留着的话，重连后的新 Say 会排在幽灵 inflight 后面，永远不 launch。
            // 另一台还在当 agent 时，只取消这只插座上的，不动它的队列。
            if still_agent {
                self.cancel_host(name);
            } else {
                self.cancel_runner(name);
            }
            if !runner_pair && !still_agent {
                self.drop_owned(name);
            } else if !still_agent {
                let owned = self.owned_by(name);
                for agent in owned {
                    self.ready.remove(&agent);
                }
            }
        } else {
            let still_agent = self.seats.get(&person).is_some_and(|s| s.agent)
                || others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.agent));
            if !still_agent {
                self.agents.remove(&person);
            }
            if self.editor.as_deref() == Some(person.as_str())
                && !self.seats.get(&person).is_some_and(|s| s.editor)
                && !others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.editor))
            {
                self.editor = None;
            }
            self.cancel_host(name);
        }
        if !present {
            return;
        }
        if let Some(w) = why.map(str::trim).filter(|w| !w.is_empty()) {
            crate::log_err(&self.data, &format!("{person} 离开: {w}"));
        }
        self.fanout(&self.presence(), None);
        self.publish_tasks();
        self.schedule();
    }

    pub(super) fn is_extra(&self, key: &str) -> bool {
        self.seats.get(key).is_some_and(|s| s.person != key)
    }

    pub(super) fn rename(&mut self, old: &str, new: &str) -> String {
        let person = self.person_of(old);
        let new = new.trim().to_string();
        if new == person {
            self.send_to(old, &ServerMsg::Name { name: new });
            return old.to_string();
        }
        if new == RUMI {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "rumi 是系统角色".into(),
                },
            );
            return old.to_string();
        }
        if !valid_name(&new) {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "名字 1-24，不能有空格或 /".into(),
                },
            );
            return old.to_string();
        }
        if self.can_merge_people(&person, &new) {
            return self.merge_people(old, &person, &new);
        }
        if self.live(&new) {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "名字已被占用".into(),
                },
            );
            return old.to_string();
        }
        let Some(tx) = self.clients.remove(old) else {
            return old.to_string();
        };
        if self.cron_subscribers.remove(old) {
            self.cron_subscribers.insert(new.to_string());
        }
        if self.task_subscribers.remove(old) {
            self.task_subscribers.insert(new.to_string());
        }
        self.clients.insert(new.clone(), tx);
        if self.agents.remove(old) {
            self.agents.insert(new.clone());
        }
        let mut moved = false;
        for mount in self.mounts.values_mut() {
            if mount.owner == old {
                mount.owner = new.clone();
                moved = true;
            }
        }
        if moved {
            save_mounts(&self.data, &self.mounts);
        }
        if self.editor.as_deref() == Some(old) {
            self.editor = Some(new.clone());
        }
        if self.editors.remove(old) {
            self.editors.insert(new.clone());
            save_editors(&self.data, &self.editors);
        }
        for job in self.jobs.values_mut() {
            if job.runner == old {
                job.runner = new.clone();
            }
            if job.host == old {
                job.host = new.clone();
            }
            if job.asker == old {
                job.asker = new.clone();
            }
            if job.to.as_deref() == Some(old) {
                job.to = Some(new.clone());
            }
            if job.watch.as_deref() == Some(old) {
                job.watch = Some(new.clone());
            }
        }
        self.rekey_dms(old, &new);
        self.rekey_seat(old, &new);
        self.send_to(&new, &ServerMsg::Name { name: new.clone() });
        let text = format!("{old} 改名为 {new}");
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.clone(),
            ts,
        });
        self.fanout(&ServerMsg::Sys { text, ts }, None);
        self.fanout(&self.presence(), None);
        new
    }

    fn can_merge_people(&self, old: &str, new: &str) -> bool {
        let old_keys = self.keys_of(old);
        let new_keys = self.keys_of(new);
        if old_keys.is_empty() || (self.live(new) && new_keys.is_empty()) {
            return false;
        }
        let devices = |keys: &[String]| {
            keys.iter()
                .filter_map(|key| self.seats.get(key))
                .map(|seat| seat.device.as_str())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let old_devices = devices(&old_keys);
        let new_devices = devices(&new_keys);
        !old_devices.contains("") && !new_devices.contains("")
    }

    /// Change the display identity without replacing another device's sockets.
    fn merge_people(&mut self, caller: &str, old: &str, new: &str) -> String {
        let source_keys = self.keys_of(old);
        let mut caller_key = new.to_string();
        let mut moved = Vec::new();
        for key in source_keys {
            let Some(mut seat) = self.seats.remove(&key) else {
                continue;
            };
            let Some(tx) = self.clients.remove(&key) else {
                continue;
            };
            seat.person = new.to_string();
            let candidate = if !self.clients.contains_key(new) {
                new.to_string()
            } else if seat.session.is_empty() {
                format!("/{new}/{}", seat.device)
            } else {
                format!("/{new}/{}/{}", seat.device, seat.session)
            };
            let target =
                if self.clients.contains_key(&candidate) || self.seats.contains_key(&candidate) {
                    format!("/{new}/{}/merged-{}", seat.device, self.next_gen())
                } else {
                    candidate
                };
            if key == caller {
                caller_key = target.clone();
            }
            if self.task_subscribers.remove(&key) {
                self.task_subscribers.insert(target.clone());
            }
            if self.cron_subscribers.remove(&key) {
                self.cron_subscribers.insert(target.clone());
            }
            if self.draining_runners.remove(&key) {
                self.draining_runners.insert(target.clone());
            }
            self.clients.insert(target.clone(), tx);
            self.seats.insert(target.clone(), seat);
            moved.push((target, key));
        }
        let host_map: std::collections::HashMap<_, _> = moved
            .iter()
            .map(|(target, source)| (source.clone(), target.clone()))
            .collect();

        if self.agents.remove(old) {
            self.agents.insert(new.to_string());
        }
        for mount in self.mounts.values_mut() {
            if mount.owner == old {
                mount.owner = new.to_string();
            }
        }
        if self.editor.as_deref() == Some(old) {
            self.editor = Some(new.to_string());
        }
        if self.editors.remove(old) {
            self.editors.insert(new.to_string());
            save_editors(&self.data, &self.editors);
        }
        for job in self.jobs.values_mut() {
            if let Some(target) = host_map.get(&job.host) {
                job.host = target.clone();
            }
            if job.runner == old {
                job.runner = new.to_string();
            }
            if job.host == old {
                job.host = new.to_string();
            }
            if job.asker == old {
                job.asker = new.to_string();
            }
            if job.to.as_deref() == Some(old) {
                job.to = Some(new.to_string());
            }
            if let Some(target) = job.watch.as_ref().and_then(|key| host_map.get(key)) {
                job.watch = Some(target.clone());
            }
            for value in [&mut job.runner, &mut job.host] {
                *value = rename_device_target(value, old, new);
            }
        }
        for event in self.reviews.values_mut() {
            if event.asker == old {
                event.asker = new.to_string();
            }
            event.runner = rename_device_target(&event.runner, old, new);
        }
        for pending in self.compacting.values_mut() {
            if let Some(target) = host_map.get(&pending.owner) {
                pending.owner = target.clone();
            }
            pending.key = rename_pair_key(&pending.key, old, new);
        }
        let device_mounts = std::mem::take(&mut self.device_mounts);
        self.device_mounts = device_mounts
            .into_iter()
            .map(|((agent, person, device), mut mount)| {
                if mount.owner == old {
                    mount.owner = new.to_string();
                }
                (
                    (
                        if agent == old { new.to_string() } else { agent },
                        if person == old {
                            new.to_string()
                        } else {
                            person
                        },
                        device,
                    ),
                    mount,
                )
            })
            .collect();
        self.rekey_dms(old, new);
        crate::agent::backends::save(&self.data, &self.mounts);
        if let Err(error) = self.save_queue() {
            crate::log_err(&self.data, &format!("改名后的任务队列保存失败：{error}"));
            self.note(&error);
        }
        self.route_epoch = self.route_epoch.wrapping_add(1);

        for (target, _) in moved {
            self.send_to(
                &target,
                &ServerMsg::Name {
                    name: new.to_string(),
                },
            );
        }
        let text = format!("{old} 已合并到 {new}");
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.clone(),
            ts,
        });
        self.fanout(&ServerMsg::Sys { text, ts }, None);
        self.fanout(&self.presence(), None);
        self.schedule();
        caller_key
    }

    pub(super) fn rekey_seat(&mut self, old: &str, new: &str) {
        if let Some(mut seat) = self.seats.remove(old) {
            seat.person = new.to_string();
            self.seats.insert(new.to_string(), seat);
        }
        for seat in self.seats.values_mut() {
            if seat.person == old {
                seat.person = new.to_string();
            }
        }
    }

    pub(super) fn rekey_dms(&mut self, old: &str, new: &str) {
        for event in self.reviews.values_mut() {
            if event.asker == old {
                event.asker = new.to_string();
            }
        }
        self.compacting.retain(|_, pending| {
            pending.owner != old && !pending.key.split('\0').any(|p| p == old)
        });
        let context_keys: Vec<_> = self
            .contexts
            .keys()
            .filter(|key| key.split('\0').any(|p| p == old))
            .cloned()
            .collect();
        for key in context_keys {
            if let Some(context) = self.contexts.remove(&key) {
                let mut parts = key.split('\0');
                let a = parts.next().unwrap_or("");
                let b = parts.next().unwrap_or("");
                self.contexts.insert(
                    pair(
                        if a == old { new } else { a },
                        if b == old { new } else { b },
                    ),
                    context,
                );
            }
        }
        let keys: Vec<String> = self
            .dms
            .keys()
            .filter(|k| k.split('\0').any(|p| p == old))
            .cloned()
            .collect();
        for key in keys {
            let Some(taken) = self.dms.remove(&key) else {
                continue;
            };
            let mut parts = key.split('\0');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            let a = if a == old { new } else { a };
            let b = if b == old { new } else { b };
            let log = self.dms.entry(pair(a, b)).or_default();
            log.extend(taken);
            trim(log);
        }
        self.save();
    }
}

fn rename_device_target(value: &str, old: &str, new: &str) -> String {
    let Some((owner, device, agent)) = crate::protocol::device_agent_parts(value) else {
        return value.to_string();
    };
    crate::protocol::device_agent_target(
        if owner == old { new } else { &owner },
        &device,
        if agent == old { new } else { &agent },
    )
}

fn rename_pair_key(value: &str, old: &str, new: &str) -> String {
    value
        .split('\0')
        .map(|part| if part == old { new } else { part })
        .collect::<Vec<_>>()
        .join("\0")
}
