//! Hub dispatch responsibility.

use super::*;

impl Inner {
    pub(super) fn on_client(&mut self, name: &str, msg: ClientMsg) -> String {
        if self.silent.contains(name) {
            return self.on_dispatch(name, msg);
        }
        if self.is_extra(name) {
            match &msg {
                ClientMsg::Rename { .. }
                | ClientMsg::Grant { .. }
                | ClientMsg::Mount { .. }
                | ClientMsg::Rumi { .. }
                | ClientMsg::Clear { .. }
                | ClientMsg::Compact { .. } => {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "这台不能改房间，用占着名字的那台".into(),
                        },
                    );
                    return name.to_string();
                }
                _ => {}
            }
        }
        let who = self.person_of(name);
        let (msg, images) = match msg {
            ClientMsg::Ask {
                text,
                to,
                runner,
                images,
            } => {
                let error = if images.is_empty() {
                    Some("没有图片".to_string())
                } else if to.is_some() && runner.is_some() {
                    Some("私信图片不能指定其他执行者".to_string())
                } else {
                    validate_images(&images).err()
                };
                if let Some(message) = error {
                    self.send_to(name, &ServerMsg::Err { message });
                    return name.to_string();
                }
                let text = if text.trim().is_empty() {
                    "请识别图片内容".to_string()
                } else {
                    text
                };
                let msg = if let Some(to) = to {
                    ClientMsg::Dm {
                        to,
                        text,
                        ask: true,
                    }
                } else {
                    ClientMsg::Say {
                        text,
                        ask: true,
                        runner,
                    }
                };
                (msg, images)
            }
            msg => (msg, Vec::new()),
        };
        match msg {
            ClientMsg::Tasks => {
                self.task_subscribers.insert(name.to_string());
                self.send_tasks(name);
            }
            ClientMsg::Task { text, runner, to } => {
                self.start_independent(name, &who, text, runner, to, false);
            }
            ClientMsg::Talk { text, runner, to } => {
                self.start_independent(name, &who, text, runner, to, true);
            }
            ClientMsg::TaskControl { id, action } => {
                if let Err(message) = self.control_task(&who, &id, action) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::Plan { job_id, items } => {
                if self.jobs.get(&job_id).is_some_and(|job| {
                    job_host(job) == name && job.life == Life::Inflight && !job.chat
                }) {
                    match crate::agent::tools::plan::validate(&items) {
                        Ok(()) => {
                            if let Err(error) = crate::jobs::save_plan(&self.data, &job_id, &items)
                            {
                                self.send_to(
                                    name,
                                    &ServerMsg::Err {
                                        message: format!("任务计划保存失败：{error}"),
                                    },
                                );
                            } else {
                                self.relay_plan(&job_id, items);
                            }
                        }
                        Err(message) => self.send_to(name, &ServerMsg::Err { message }),
                    }
                } else {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "计划不属于当前执行".into(),
                        },
                    );
                }
            }
            ClientMsg::Ask { .. } => unreachable!("image requests are normalized by on_client"),
            ClientMsg::Join { .. } => {}
            ClientMsg::Assign {
                text,
                runner,
                from,
                to,
                loop_on,
                loop_max,
            } => {
                return self.dispatch(name, text, runner, from, to, loop_on, loop_max);
            }
            ClientMsg::Rename { name: next } => return self.rename(name, &next),
            ClientMsg::Grant { name: who, on } => return self.grant(name, &who, on),
            ClientMsg::Mount {
                name: who,
                on,
                cwd,
                context,
            } => return self.mount(name, &who, on, cwd, context),
            ClientMsg::Ready { name: who, on } => return self.voice_ready(name, &who, on),
            ClientMsg::Rumi { to, text } => return self.rumi_say(name, &to, &text),
            ClientMsg::Clear { to } => return self.clear(name, to),
            ClientMsg::Compact { to } => {
                if let Err(message) = self.start_compact(name, to) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                return name.to_string();
            }
            ClientMsg::CompactResult { id, summary, error } => {
                if let Err(message) = self.finish_compact(name, &id, summary, error) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                return name.to_string();
            }
            ClientMsg::Say { text, ask, runner } => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    return name.to_string();
                }
                let raw = runner.filter(|r| !r.is_empty());
                let rumi_edit = ask && raw.as_deref().is_some_and(crate::protocol::is_rumi);
                let runner = if rumi_edit {
                    who.clone()
                } else {
                    raw.unwrap_or_else(|| who.clone())
                };
                if ask && !rumi_edit && self.runner_host(&runner).is_none() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: crate::agent::backends::offline_reason(
                                &runner,
                                self.counts(&runner),
                            ),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let id = nid();
                let shown = image_caption(&text, &images);
                let entry = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Room,
                    from: who.clone(),
                    to: None,
                    text: shown.clone(),
                    ts,
                };
                self.push_room(entry);
                self.fanout(
                    &ServerMsg::Msg {
                        id,
                        scope: Scope::Room,
                        from: who.clone(),
                        to: None,
                        text: shown,
                        ts,
                    },
                    None,
                );
                if rumi_edit {
                    self.start_rumi(&who, text, images);
                } else if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    self.assign(&runner, Scope::Room, &who, None, text, flags);
                }
            }
            ClientMsg::Dm { to, text, ask } => {
                let to = to.trim().to_string();
                let text = text.trim().to_string();
                if to.is_empty() || text.is_empty() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "用法 /dm 名字 内容".into(),
                        },
                    );
                    return name.to_string();
                }
                if to == who {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "不能私信自己".into(),
                        },
                    );
                    return name.to_string();
                }
                if !self.live(&to) {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: format!("{to} 不在线"),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let id = nid();
                let shown = image_caption(&text, &images);
                let hist = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown.clone(),
                    ts,
                };
                self.push_dm(&who, &to, hist);
                let msg = ServerMsg::Msg {
                    id,
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown,
                    ts,
                };
                self.send_person(&who, &msg);
                self.send_person(&to, &msg);
                if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    self.assign(&to, Scope::Dm, &who, Some(to.clone()), text, flags);
                }
            }
            ClientMsg::Prog {
                job_id,
                scope,
                asker,
                to,
                phase,
                text,
            } => {
                let _ = scope;
                let _ = asker;
                let _ = to;
                let Some(job) = self.jobs.get(&job_id) else {
                    return name.to_string();
                };
                if job_host(job) != name || job.life != Life::Inflight {
                    return name.to_string();
                }
                match phase {
                    Phase::Pulse => {}
                    Phase::Streaming | Phase::Replace => {
                        // 不扇出。仍记下全文，空 Done 和前一段进度还能用。
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            match phase {
                                Phase::Streaming => job.answer.push_str(&text),
                                Phase::Replace => job.answer = text,
                                _ => {}
                            }
                        }
                    }
                    Phase::Thinking | Phase::Note => {
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            let step = text.trim();
                            if !step.is_empty() {
                                job.status = step.to_string();
                            }
                        }
                        let Some(job) = self.jobs.get(&job_id) else {
                            return name.to_string();
                        };
                        let watch = job.watch.clone();
                        let msg = ServerMsg::Prog {
                            job_id,
                            scope: job.scope,
                            asker: job.asker.clone(),
                            runner: shown_runner(job),
                            to: job.to.clone(),
                            phase,
                            text,
                            ts: now_ms(),
                        };
                        self.relay_prog(&msg, watch.as_deref());
                    }
                    Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                    Phase::Done | Phase::Error => {
                        self.finish_inflight(name, &job_id, phase, text);
                    }
                }
            }
        }
        name.to_string()
    }

    pub(super) fn start_rumi(&mut self, asker: &str, text: String, images: Vec<Image>) {
        let Some(editor) = self.editor.clone() else {
            self.note("rumi 的工作空间不在线");
            return;
        };
        if !self.live(&editor) {
            self.editor = None;
            self.note("rumi 的工作空间不在线");
            return;
        }
        let may_edit = self.editors.contains(asker);
        let mut flags = AskFlags::task(None);
        flags.edit = may_edit;
        flags.rumi = true;
        flags.images = images;
        self.assign(RUMI, Scope::Room, asker, None, text, flags);
    }

    pub(super) fn rumi_say(&mut self, who: &str, to: &str, text: &str) -> String {
        if self.editor.as_deref() != Some(who) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "只有工作空间能代表 rumi".into(),
                },
            );
            return who.to_string();
        }
        let text = text.trim();
        if to.is_empty() || text.is_empty() {
            return who.to_string();
        }
        self.note(text);
        who.to_string()
    }

    pub(super) fn on_dispatch(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
            ClientMsg::Assign {
                text,
                runner,
                from,
                to,
                loop_on,
                loop_max,
            } => self.dispatch(name, text, runner, from, to, loop_on, loop_max),
            _ => {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "只能派发".into(),
                    },
                );
                name.to_string()
            }
        }
    }

    pub(super) fn dispatch(
        &mut self,
        session: &str,
        text: String,
        runner: Option<String>,
        from: Option<String>,
        to: Option<String>,
        loop_on: Option<bool>,
        loop_max: Option<u32>,
    ) -> String {
        let text = text.trim().to_string();
        if text.is_empty() {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "缺少任务文本".into(),
                },
            );
            return session.to_string();
        }
        let from = from.unwrap_or_default();
        let from = from.trim().to_string();
        if !valid_source(&from) {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "来源 1-24，不能有 /".into(),
                },
            );
            return session.to_string();
        }
        let peer = to.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(peer) = peer {
            if !self.live(&peer) {
                self.send_to(
                    session,
                    &ServerMsg::Err {
                        message: format!("{peer} 不在线"),
                    },
                );
                return session.to_string();
            }
            let note = dispatch_notice(&from, &text);
            let ts = now_ms();
            self.push_dm(
                &from,
                &peer,
                Hist::Sys {
                    text: note.clone(),
                    ts,
                },
            );
            let msg = ServerMsg::Sys { text: note, ts };
            self.send_to(session, &msg);
            self.send_person(&peer, &msg);
            let mut flags = AskFlags::task(Some(session.to_string()));
            flags.loop_on = loop_on.unwrap_or(false);
            if let Some(max) = loop_max {
                flags.loop_max = crate::agent::job_loop::clamp_max(max);
            }
            self.assign(&peer, Scope::Dm, &from, Some(peer.clone()), text, flags);
            return session.to_string();
        }
        let runner = match self.resolve_runner(runner.as_deref()) {
            Ok(name) => name,
            Err(message) => {
                self.send_to(session, &ServerMsg::Err { message });
                return session.to_string();
            }
        };
        self.note(&dispatch_notice(&from, &text));
        let mut flags = AskFlags::task(Some(session.to_string()));
        flags.loop_on = loop_on.unwrap_or(false);
        if let Some(max) = loop_max {
            flags.loop_max = crate::agent::job_loop::clamp_max(max);
        }
        let text = if flags.loop_on {
            self.resume_context(&from, &runner, text, &mut flags)
        } else {
            text
        };
        self.assign(&runner, Scope::Room, &from, None, text, flags);
        session.to_string()
    }

    pub(super) fn resolve_runner(&self, explicit: Option<&str>) -> Result<String, String> {
        let explicit = explicit.map(|name| {
            let name = name.trim();
            if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            }
        });
        let names = self.dispatch_agents();
        crate::agent::backends::choose_runner(
            explicit,
            &names,
            |name| self.runner_host(name).is_some(),
            |name| self.counts(name),
        )
    }

    // Archive this dispatch without publishing room/history chat.
}
