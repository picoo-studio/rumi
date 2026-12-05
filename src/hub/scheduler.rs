//! One conversation lane and non-preemptive background lanes per execution node.
//! 对话 lane 与任务 lane 同容量（默认都取 BACKGROUND_SLOTS），不再固定一条。
//! 上限的解析在 crate::limits：`{data}/execution-nodes.json` 的 default / nodes / session。
//! 缺文件才回落 BACKGROUND_SLOTS；配错（0 或非法）就报错不派发。

use super::*;

pub(super) fn spawn_freshness(inner: &Arc<Mutex<Inner>>, cwd: PathBuf) {
    let _ = inner;
    let _ = cwd;
}

pub(super) fn normalize_resources(resources: Vec<String>) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for key in resources {
        let key = key.trim();
        if key.is_empty() || key.chars().any(char::is_control) {
            return Err("资源标识不能为空或包含控制字符".into());
        }
        keys.push(key.to_string());
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

pub(super) fn load_queue(data: &Path) -> std::io::Result<HashMap<String, Job>> {
    let path = data.join("log/queue.json");
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let jobs: Vec<Job> = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    let mut queue = HashMap::new();
    for job in jobs {
        if job.life != Life::Queued || interactive(data, &job) || queue.contains_key(&job.id) {
            return Err(std::io::Error::other("待处理队列快照无效"));
        }
        if crate::dispatch_log::task::owner(data, &job.id)
            .and_then(|id| crate::dispatch_log::task::load(data, &id))
            .is_some_and(|record| {
                crate::dispatch_log::task::answer_withdrawn(&record, &job.submission_id)
            })
        {
            continue;
        }
        queue.insert(job.id.clone(), job);
    }
    Ok(queue)
}

/// 两条交互任务是否抢同一条 lane：只有宿主解析得出且相同才算抢。
///
/// 宿主管不出来的一律不挡路——那是正在收尾或要判死的席位，拿它挡人只会白等。
fn shares_lane(this_host: &Option<String>, other_host: &Option<String>) -> bool {
    other_host.is_some() && other_host == this_host
}

impl Inner {
    pub(super) fn execution_node(&self, host: &str) -> String {
        self.seats
            .get(host)
            .map(|seat| rumi_core::protocol::device_agent_target(&seat.person, &seat.device, ""))
            // Legacy sockets have no device identity and share the legacy pool.
            .unwrap_or_default()
    }

    pub(super) fn node_background_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && self.execution_node(&job.host) == node
            })
            .count()
    }

    /// 用户任务占的槽：后台且不是定时任务派发的卡。
    pub(super) fn node_task_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && !job.cron
                    && self.execution_node(&job.host) == node
            })
            .count()
    }

    /// 定时任务占的专用槽。
    pub(super) fn node_cron_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && job.cron
                    && self.execution_node(&job.host) == node
            })
            .count()
    }

    pub(super) fn node_cron_limit(&self, _host: &str) -> Result<usize, String> {
        Ok(crate::limits::NodeLimits::load(&self.data)?.cron())
    }

    /// 本机执行位的生效值：本机节点名 > default > 常量；配错就报错，调用方不派发。
    pub(super) fn node_background_limit(&self, host: &str) -> Result<usize, String> {
        crate::limits::background_limit(&self.data, &self.execution_node(host))
    }

    /// 对话 lane 的生效容量：本机节点名 > default > 任务 lane 同容量。
    pub(super) fn node_session_limit(&self, host: &str) -> Result<usize, String> {
        crate::limits::session_limit(&self.data, &self.execution_node(host))
    }

    pub(super) fn validate_dependencies(
        &self,
        who: &str,
        id: &str,
        mut dependencies: Vec<String>,
    ) -> Result<Vec<String>, String> {
        if dependencies.is_empty() {
            return Ok(dependencies);
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let visible: HashSet<_> = crate::dispatch_log::task::view(&self.data, &rows, who)
            .into_iter()
            .map(|task| task.id)
            .collect();
        let records: HashMap<_, _> = crate::dispatch_log::task::list(&self.data)
            .into_iter()
            .filter(|record| visible.contains(&record.id))
            .map(|record| (record.id.clone(), record))
            .collect();
        dependencies.sort();
        dependencies.dedup();
        let mut visited = HashSet::new();
        let mut active = HashSet::new();
        let mut stack: Vec<_> = dependencies.iter().cloned().map(|id| (id, false)).collect();
        while let Some((dependency, exiting)) = stack.pop() {
            if exiting {
                active.remove(&dependency);
                visited.insert(dependency);
                continue;
            }
            if dependency == id || active.contains(&dependency) {
                return Err("任务依赖不能引用自身或形成循环".into());
            }
            if visited.contains(&dependency) {
                continue;
            }
            let record = records
                .get(&dependency)
                .ok_or("依赖任务不存在或不可见；请指定完整任务 id")?;
            active.insert(dependency.clone());
            stack.push((dependency, true));
            stack.extend(record.depends_on.iter().cloned().map(|id| (id, false)));
        }
        Ok(dependencies)
    }

    fn activate_pending(&mut self) {
        let snapshots = crate::dispatch_log::task::matching(&self.data, |record| {
            !record.deleted && !record.pending.is_empty()
        });
        if !snapshots.iter().any(|record| !record.pending.is_empty()) {
            return;
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for snapshot in snapshots {
            let Some(mut record) = crate::dispatch_log::task::load(&self.data, &snapshot.id) else {
                self.review_error(&snapshot.source.from, "续派任务记录无法读取");
                continue;
            };
            let Some(pending) = record.pending.first().cloned() else {
                continue;
            };
            if pending.ready_at_ms > 0 && now_ms() < pending.ready_at_ms {
                continue;
            }
            if crate::dispatch_log::task::answer_withdrawn(&record, &pending.submission_id) {
                record.pending.remove(0);
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("撤回待办清理失败：{error}"));
                }
                continue;
            }
            if record
                .confirmation
                .as_ref()
                .and_then(|confirmation| confirmation.answer.as_ref())
                .is_some_and(|answer| answer.submission_id == pending.submission_id)
                && rows.iter().any(|row| {
                    row.submission_id == pending.submission_id
                        && row.parent == pending.parent
                        && row.runner == pending.runner
                        && row.task == pending.text
                })
            {
                record.pending.remove(0);
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(
                        &record.source.from,
                        &format!("确认续派待办消费失败：{error}"),
                    );
                }
                continue;
            }
            if record.deleted || record.status == crate::dispatch_log::task::TaskStatus::Cancelled {
                record.pending.clear();
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("清空续派待办失败：{error}"));
                }
                continue;
            }
            // A queued job may already be durable when consuming its task todo failed.
            if self.jobs.values().any(|job| {
                job.parent == pending.parent
                    && job.runner == pending.runner
                    && job.text == pending.text
            }) {
                record.pending.remove(0);
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("续派待办确认失败：{error}"));
                }
                continue;
            }
            if record.pending.is_empty()
                || matches!(
                    record.status,
                    crate::dispatch_log::task::TaskStatus::Paused
                        | crate::dispatch_log::task::TaskStatus::Blocked
                        | crate::dispatch_log::task::TaskStatus::Cancelled
                )
                || self.jobs.values().any(|job| {
                    !interactive(&self.data, job)
                        && crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
                            == Some(&record.id)
                })
            {
                continue;
            }
            let waiting_again = record.confirmation.as_ref().is_some_and(|confirmation| {
                confirmation.question.title == "离线排队超时"
                    && confirmation.answer.as_ref().is_some_and(|answer| {
                        answer.submission_id == pending.submission_id
                            && answer.choice.as_deref() == Some("continue_wait")
                    })
            });
            let runner =
                pinned_runner_parts(&pending.runner, &record.execution_device, pending.rumi);
            if self.runner_host(&runner).is_none()
                && !waiting_again
                && !(rumi_core::protocol::is_device_agent_target(&runner)
                    && self.resolve_runner(Some(&runner)).is_ok())
            {
                continue;
            }
            let mut flags = AskFlags::task(pending.watch.clone());
            flags.parent = pending.parent.clone();
            flags.relay_path = pending.relay_path.clone();
            flags.edit = pending.edit;
            flags.rumi = pending.rumi;
            flags.review_of = pending.review_of.clone();
            flags.submission_id = pending.submission_id.clone();
            flags.goal = Some(record.goal.clone());
            flags.task = true;
            flags.managed = crate::dispatch_log::query(
                &self.data,
                &crate::dispatch_log::JobQuery {
                    id: Some(record.id.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            if self
                .assign(
                    &runner,
                    if record.scope == "room" {
                        Scope::Room
                    } else {
                        Scope::Dm
                    },
                    &record.source.from,
                    pending.to.clone(),
                    pending.text.clone(),
                    flags,
                )
                .is_some()
            {
                if let Some(mut current) = crate::dispatch_log::task::load(&self.data, &record.id) {
                    if current.pending.first() == Some(&pending) {
                        current.pending.remove(0);
                    }
                    if let Err(error) = crate::dispatch_log::task::save(&self.data, &current) {
                        self.review_error(
                            &record.source.from,
                            &format!("续派待办确认失败：{error}"),
                        );
                    }
                } else {
                    self.review_error(&record.source.from, "续派待办确认时任务记录无法读取");
                }
            }
        }
    }

    /// 待开始的卡自动进排队：口径是「所有待开始任务都可以进入排队」。
    ///
    /// 这里只负责把卡变成一条真实的 job。依赖未完成、待拍板问题、席位不足都由
    /// `waiting_reason` 在队列里拦，不在这里各自重写一遍，避免两处口径打架。
    pub(super) fn queue_planned_tasks(&mut self) {
        use crate::dispatch_log::task::{self, TaskStatus};
        let planned = task::matching(&self.data, |record| {
            !record.deleted && record.status == TaskStatus::Planned && !record.pause_req
        });
        if planned.is_empty() {
            return;
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for record in planned {
            let parent = record.jobs.last().cloned().unwrap_or_default();
            // 卡上已经有活的 job：走既有调度路径，别重复开线。
            if self.jobs.values().any(|job| {
                job.parent == parent
                    || crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
                        == Some(record.id.as_str())
            }) {
                continue;
            }
            // 没有历史执行链：续跑无从下手，留给人显式启动。
            let Some(origin) = crate::dispatch_log::root(&rows, &parent) else {
                continue;
            };
            let asker = if record.source.from.trim().is_empty() {
                origin.from.clone()
            } else {
                record.source.from.clone()
            };
            let runner = pinned_runner_parts(
                &record.runner,
                &record.execution_device,
                rumi_core::protocol::is_rumi(&record.runner),
            );
            if self.runner_host(&runner).is_none()
                && !(rumi_core::protocol::is_device_agent_target(&runner)
                    && self.resolve_runner(Some(&runner)).is_ok())
            {
                continue;
            }
            let (scope, peer) = match record.scope.as_str() {
                "dm" if origin.from == asker => (Scope::Dm, Some(origin.runner.clone())),
                "dm" => (Scope::Dm, Some(origin.from.clone())),
                _ => (Scope::Room, None),
            };
            let mut flags = AskFlags::task(None);
            flags.parent = parent;
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(record.goal.clone());
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.edit = rumi_core::protocol::is_rumi(&runner) && self.editors.contains(&asker);
            let text =
                crate::dispatch_log::control::resume_prompt(&record.id, &record.goal, "", None);
            if self
                .assign(&runner, scope, &asker, peer, text, flags)
                .is_none()
            {
                continue;
            }
            if let Some(mut current) = task::load(&self.data, &record.id) {
                if current.status == TaskStatus::Planned {
                    current.status = TaskStatus::Queued;
                    current.result = format!("自动排队：待开始卡片已进入执行队列（{runner}）");
                    current.updated_ms = rumi_core::protocol::now_ms();
                    if let Err(error) = task::save(&self.data, &current) {
                        self.review_error(&asker, &format!("待开始卡片入队状态保存失败：{error}"));
                    }
                }
            }
        }
    }

    pub(super) fn settle_answered_confirmations(&mut self) -> bool {
        use crate::dispatch_log::{control, task};
        crate::dispatch_log::enable_cache(&self.data);
        let records = task::matching(&self.data, |record| {
            !record.deleted
                && (matches!(
                    record.status,
                    task::TaskStatus::Blocked | task::TaskStatus::Planned
                ) || (record.status == task::TaskStatus::Queued && record.pending.is_empty()))
                && record.confirmation.as_ref().is_some_and(|confirmation| {
                    confirmation.answer.is_some() && !confirmation.withdrawn
                })
                && !self.jobs.values().any(|job| {
                    !interactive(&self.data, job)
                        && job.review_of.is_empty()
                        && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
                })
        });
        if records.is_empty() {
            return false;
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut changed = false;
        for mut record in records {
            // An answered queued snapshot without a job or todo lost its continuation.
            let orphaned = record.status == task::TaskStatus::Queued;
            if orphaned {
                record.status = task::TaskStatus::Blocked;
            }
            let result = control::settle_answered_confirmation(&mut record, &rows)
                .and_then(|_| task::save(&self.data, &record).map_err(|error| error.to_string()));
            if let Err(error) = result {
                self.review_error(
                    &record.source.from,
                    &format!("已答待决任务状态恢复失败：{error}"),
                );
                if orphaned {
                    record.status = task::TaskStatus::Paused;
                    record.result = format!("已答待决任务无法续跑：{error}");
                    record.updated_ms = now_ms();
                    match task::save(&self.data, &record) {
                        Ok(()) => changed = true,
                        Err(error) => self.review_error(
                            &record.source.from,
                            &format!("空壳排队状态修正失败：{error}"),
                        ),
                    }
                }
            } else {
                changed = true;
            }
        }
        changed
    }

    pub(super) fn save_queue(&self) -> Result<(), String> {
        let mut jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !interactive(&self.data, job))
            .collect();
        jobs.sort_by_key(|job| job.seq);
        let write = || -> std::io::Result<()> {
            let dir = self.data.join("log");
            std::fs::create_dir_all(&dir)?;
            let bytes = serde_json::to_vec(&jobs).map_err(std::io::Error::other)?;
            let tmp = dir.join("queue.json.tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(tmp, dir.join("queue.json"))
        };
        write().map_err(|error| {
            let message = format!("待处理队列保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })
    }
}

impl Inner {
    pub(super) fn queue_order(&self, id: &str) -> u64 {
        let mut pending: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat && !job.held)
            .collect();
        pending.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then(a.seq.cmp(&b.seq))
                .then(a.id.cmp(&b.id))
        });
        pending
            .iter()
            .position(|job| job.id == id)
            .map_or(0, |i| i as u64 + 1)
    }

    pub(super) fn update_task(
        &mut self,
        who: &str,
        id: &str,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
    ) -> Result<(), String> {
        if priority.is_none() && resources.is_none() && depends_on.is_none() {
            return Err("缺少优先级、资源或依赖更新".into());
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let task = crate::dispatch_log::task::view_with_deleted(&self.data, &rows, who)
            .into_iter()
            .find(|task| task.id == id || task.job_id == id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let mut record =
            crate::dispatch_log::task::load(&self.data, &task.id).ok_or("任务记录不存在")?;
        // 软删卡与旧记录的 source.from 常为空串：不拦，否则这类卡永远改不动；
        // 有提出人的卡仍只允许本人改。
        if !record.source.from.trim().is_empty() && record.source.from != who {
            return Err("只能更新自己提出的任务".into());
        }
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let old_job = live.as_ref().and_then(|id| self.jobs.get(id)).cloned();
        if (resources.is_some() || depends_on.is_some())
            && old_job
                .as_ref()
                .is_some_and(|job| job.life == Life::Inflight)
        {
            return Err("执行中的资源或依赖不能修改；请明确暂停该任务后再更新".into());
        }
        if let Some(priority) = priority {
            record.priority = priority;
        }
        if let Some(resources) = resources {
            record.resources = normalize_resources(resources)?;
        }
        if let Some(dependencies) = depends_on {
            record.depends_on = self.validate_dependencies(who, &task.id, dependencies)?;
        }
        let originals: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                if id == task.id {
                    job.id == task.id
                        || crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
                            == Some(&task.id)
                } else {
                    live.as_deref() == Some(&job.id)
                }
            })
            .cloned()
            .collect();
        for original in &originals {
            let job = self.jobs.get_mut(&original.id).unwrap();
            job.priority = record.priority;
            job.resources = record.resources.clone();
            job.depends_on = record.depends_on.clone();
        }
        if let Err(error) = self.save_queue() {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            return Err(error);
        }
        if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            self.save_queue()?;
            return Err(format!("任务调度信息保存失败：{error}"));
        }
        crate::dispatch_log::task::append_log(
            &self.data,
            &task.id,
            "schedule:update",
            None,
            &task.job_id,
            who,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn verify_task(
        &mut self,
        who: &str,
        id: &str,
        results: Vec<rumi_core::protocol::AcceptanceResult>,
    ) -> Result<(), String> {
        let record = if let Some(record) = crate::dispatch_log::task::load(&self.data, id) {
            record
        } else {
            let task_id = crate::dispatch_log::task::owner(&self.data, id)
                .ok_or("任务不存在或不可见；请指定完整任务 id")?;
            crate::dispatch_log::task::load(&self.data, &task_id)
                .ok_or("任务不存在或不可见；请指定完整任务 id")?
        };
        self.ensure_verify_allowed(who, &record)?;
        crate::dispatch_log::task::apply_acceptance_results(&self.data, &record.id, results)?;
        self.publish_tasks();
        Ok(())
    }

    fn ensure_verify_allowed(
        &self,
        who: &str,
        record: &crate::dispatch_log::task::TaskRecord,
    ) -> Result<(), String> {
        if self.may_write_acceptance(who, record) {
            Ok(())
        } else {
            Err("只有工作区主人或该任务的负责人可以写入验收结论".into())
        }
    }

    fn may_write_acceptance(
        &self,
        who: &str,
        record: &crate::dispatch_log::task::TaskRecord,
    ) -> bool {
        let who = who.trim();
        if who.is_empty() {
            return false;
        }
        // 代主人执行的 rumi 与主人同等：任务由主人提出时允许写验收。
        self.is_workspace_owner(who)
            || self.is_task_assignee(who, &record.runner)
            || self.acts_for_owner(who, &record.source.from)
    }

    /// 工作区主人的人名，或主人在线 seat 的设备名（同一人用设备名登录时的创建人），
    /// 或本机 OS 登录用户名（CLI、cron 与任务卡记的提出人往往是登录用户而不是人名）。
    pub(super) fn is_workspace_owner_identity(&self, name: &str) -> bool {
        self.is_workspace_owner_identity_with(name, &local_os_user())
    }

    pub(super) fn is_workspace_owner_identity_with(&self, name: &str, local_user: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        if self.is_workspace_owner(name) {
            return true;
        }
        let Some(owner) = self.editor.as_deref() else {
            return false;
        };
        let short = |device: &str| device.split('.').next().unwrap_or(device).to_string();
        let local_user = local_user.trim();
        if !local_user.is_empty() && name.eq_ignore_ascii_case(local_user) {
            return true;
        }
        self.seats.values().any(|seat| {
            seat.person == owner && short(&seat.device).eq_ignore_ascii_case(&short(name))
        })
    }

    /// 代主人操作：对象（任务/定时任务）由工作区主人提出，操作者是主人本人或代主人执行的 rumi。
    pub(super) fn acts_for_owner(&self, who: &str, requester: &str) -> bool {
        self.is_workspace_owner_identity(requester)
            && (self.is_workspace_owner_identity(who) || rumi_core::protocol::is_rumi(who))
    }

    pub(super) fn is_workspace_owner(&self, who: &str) -> bool {
        self.editor
            .as_deref()
            .is_some_and(|editor| self.same_identity(editor, who))
    }

    fn is_task_assignee(&self, who: &str, runner: &str) -> bool {
        let runner = runner.trim();
        !runner.is_empty() && self.same_identity(runner, who)
    }

    pub(super) fn same_identity(&self, expected: &str, actual: &str) -> bool {
        let expected = expected.trim();
        let actual = actual.trim();
        crate::dispatch_log::control::same_requester_identity(expected, actual)
            || crate::dispatch_log::control::same_requester_identity(
                &self.person_of(expected),
                &self.person_of(actual),
            )
    }

    pub(super) fn task_job(&self, id: &str) -> Result<Option<String>, String> {
        if self.jobs.contains_key(id) {
            return Ok(Some(id.into()));
        }
        let mut jobs = self.jobs.values().filter(|job| {
            job.id == id
                || crate::dispatch_log::task::owner(&self.data, &job.id).as_deref() == Some(id)
        });
        let candidates: Vec<_> = jobs.by_ref().collect();
        let active: Vec<_> = candidates
            .iter()
            .filter(|job| job.life == Life::Inflight)
            .collect();
        if let [job] = active.as_slice() {
            return Ok(Some(job.id.clone()));
        }
        let first = candidates
            .iter()
            .min_by_key(|job| job.seq)
            .map(|job| job.id.clone());
        if candidates.iter().all(|job| job.held) {
            return Ok(first);
        }
        if candidates.len() > 1 {
            return Err("任务链有多个待执行项；请先明确具体任务，未改变任何状态".into());
        }
        Ok(first)
    }

    fn conflicts(&self, left: &Job, right: &Job) -> bool {
        let root = |job: &Job| {
            crate::dispatch_log::task::owner(&self.data, &job.id).unwrap_or_else(|| job.id.clone())
        };
        let (a, b) = (root(left), root(right));
        if a == b
            || crate::dispatch_log::task::merge_sources(&self.data, &a).contains(&b)
            || crate::dispatch_log::task::merge_sources(&self.data, &b).contains(&a)
        {
            return true;
        }
        left.resources
            .iter()
            .any(|key| right.resources.contains(key))
    }

    pub(super) fn runner_host_for_job(&self, job: &Job) -> Option<String> {
        self.execution_job_host(job)
            .filter(|host| !self.draining_runners.contains(host))
    }

    pub(super) fn eligible(&self, job: &Job) -> bool {
        self.waiting_reason(job).is_none()
    }

    pub(super) fn waiting_reason(&self, job: &Job) -> Option<String> {
        if job.held {
            return Some("已暂停，等待显式继续".into());
        }
        if let Some(id) = crate::dispatch_log::task::owner(&self.data, &job.id) {
            let sources = crate::dispatch_log::task::merge_sources(&self.data, &id);
            if !sources.is_empty()
                && (self.jobs.values().any(|other| {
                    sources.contains(&other.id)
                        || crate::dispatch_log::task::owner(&self.data, &other.id)
                            .is_some_and(|id| sources.contains(&id))
                }) || sources.iter().any(|id| {
                    crate::dispatch_log::task::load(&self.data, id)
                        .is_some_and(|record| !record.pending.is_empty())
                }))
            {
                return Some("等待合并来源任务结束或待决问题处理".into());
            }
        }
        if crate::dispatch_log::task::owner(&self.data, &job.id)
            .and_then(|id| crate::dispatch_log::task::load(&self.data, &id))
            .is_some_and(|record| {
                crate::dispatch_log::task::answer_withdrawn(&record, &job.submission_id)
            })
        {
            return Some("确认回答已撤回，等待重新确认".into());
        }
        for id in &job.depends_on {
            match crate::dispatch_log::task::load(&self.data, id) {
                None => return Some(format!("等待依赖 {id}（记录缺失或无法读取）")),
                Some(record) if record.deleted => {
                    return Some(format!("等待依赖 {id}（已删除，需调整依赖）"));
                }
                Some(record) if record.status != crate::dispatch_log::task::TaskStatus::Done => {
                    return Some(format!("等待依赖 {id}（{}）", record.status.as_str()));
                }
                _ => {}
            }
        }
        if !interactive(&self.data, job)
            && crate::dispatch_log::task::owner(&self.data, &job.id)
                .as_deref()
                .is_some_and(|task_id| self.task_has_pending_gate(task_id))
        {
            return Some("任务存在待决问题，等待确认".into());
        }
        let runner = &shown_runner(job);
        let host = self.runner_host_for_job(job);
        if host.is_none() {
            if self.is_configured_bot(runner) {
                return Some("等待执行席位（bot 已可用）".into());
            }
            if self.runner_host(runner).is_some() && self.execution_job_host(job).is_none() {
                return Some("等待同设备带工具执行席位（已排除无工具连接）".into());
            }
            if self.assignee_missing(runner) {
                return Some(crate::dispatch_log::task::MISSING_ASSIGNEE.to_string());
            }
            if let Some((_, device, _)) = rumi_core::protocol::device_agent_parts(runner) {
                let reason = self
                    .offline_queue_pin_reason(job)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "仓库卡：连续离线满 {}ms 后尝试改派在线同仓设备；无合格设备则继续等待",
                            self.offline_queue_reroute_ms()
                        )
                    });
                return Some(format!("等待设备 {device}（执行者 {runner}；{reason}）"));
            }
            return Some(format!("等待执行者 {runner} 接通（需在线且有执行定义）"));
        }
        // 交互 lane 只看有没有卡：有卡就排卡，没卡才算一场对话。
        let foreground = interactive(&self.data, job);
        let active: Vec<_> = self
            .jobs
            .values()
            .filter(|other| other.id != job.id && other.life == Life::Inflight)
            .collect();
        if foreground {
            // 交互 lane 按执行宿主分池：一台设备各有一池，别人的问话不排在自己前面。
            // 池的容量跟任务 lane 一致（缺省 BACKGROUND_SLOTS），只有真占满才排队；
            // 宿主解析不出的在跑任务不挡路，交判死去收。
            let this_host = host.clone();
            let running: Vec<_> = active
                .iter()
                .filter(|other| interactive(&self.data, other))
                .filter(|other| shares_lane(&this_host, &self.runner_host_for_job(other)))
                .collect();
            let limit = match self.node_session_limit(host.as_deref().unwrap_or_default()) {
                Ok(limit) => limit,
                Err(error) => return Some(error),
            };
            if running.len() >= limit {
                return Some(format!(
                    "等待对话任务 {}（{}；对话槽位 {}/{}）",
                    running[0].id,
                    shown_runner(running[0]),
                    running.len(),
                    limit
                ));
            }
            return None;
        }
        let background: Vec<_> = active
            .into_iter()
            .filter(|other| !interactive(&self.data, other))
            .collect();
        if job.cron {
            // 定时任务走专用槽：不与用户任务抢，也不因任务排队而饿死。
            let host = host.unwrap();
            let limit = match self.node_cron_limit(&host) {
                Ok(limit) => limit,
                Err(error) => return Some(error),
            };
            if self.node_cron_count(&host) >= limit {
                return Some(format!(
                    "等待定时任务槽位（{}/{}）",
                    self.node_cron_count(&host),
                    limit
                ));
            }
            return None;
        }
        if let Some(other) = background.iter().find(|other| self.conflicts(job, other)) {
            return Some(format!(
                "等待任务 {}（{}；任务链或资源冲突）",
                other.id,
                shown_runner(other)
            ));
        }
        let host = host.unwrap();
        let limit = match self.node_background_limit(&host) {
            Ok(limit) => limit,
            Err(error) => return Some(error),
        };
        if self.node_task_count(&host) >= limit {
            return Some(format!(
                "等待后台槽位：{}",
                background
                    .iter()
                    .map(|other| format!("{}（{}）", other.id, shown_runner(other)))
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        None
    }

    /// Re-evaluate every candidate, rather than blocking independent work behind
    /// a higher-priority job that currently conflicts.
    pub(super) fn schedule(&mut self) {
        if self.scheduling {
            return;
        }
        self.scheduling = true;
        let reconciled = self.reconcile_running_task_liveness(None, now_ms());
        let retired = self.retire_pending_reviews();
        let settled = self.settle_answered_confirmations();
        self.activate_pending();
        self.queue_planned_tasks();
        self.apply_offline_queue_timeout(now_ms(), self.offline_queue_reroute_ms());
        loop {
            let next = self
                .jobs
                .values()
                .filter(|job| job.life == Life::Queued && self.eligible(job))
                .max_by(|a, b| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| b.seq.cmp(&a.seq))
                        .then_with(|| b.id.cmp(&a.id))
                })
                .map(|job| job.id.clone());
            let Some(id) = next else { break };
            self.launch(&id);
            if self
                .jobs
                .get(&id)
                .is_some_and(|job| job.life == Life::Queued)
            {
                break;
            }
        }
        let waiting: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued)
            .map(|job| {
                let reason = self
                    .waiting_reason(job)
                    .unwrap_or_else(|| "等待调度派发".into());
                (
                    job.id.clone(),
                    format!("{} 正在处理（排队中：{reason}）", shown_runner(job)),
                )
            })
            .filter(|(id, status)| self.jobs[id].status != *status)
            .collect();
        let changed = !waiting.is_empty();
        for (id, status) in waiting {
            self.update_status(&id, status);
        }
        self.scheduling = false;
        if changed || settled || retired || reconciled {
            self.publish_tasks();
        }
    }
}

/// 本机 OS 登录用户名：CLI、cron 与任务卡记录的提出人常是登录用户（如 sm0397），
/// 而工作区主人记的是人名；同一台机器上这两个名字指同一个人。
pub(super) fn local_os_user() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod lane_tests {
    use super::*;

    /// 交互 lane 按设备分池：不同宿主的两个人不许互相排队。
    #[test]
    fn lane_is_per_host_not_global() {
        let mac = Some("briefguodeMac-Studio".to_string());
        let smc = Some("SMC20502".to_string());
        assert!(shares_lane(&mac, &mac), "同一台设备仍要互斥");
        assert!(!shares_lane(&mac, &smc), "两台设备不该互相排队");
        assert!(!shares_lane(&mac, &None), "宿主管不出来的不挡路");
        assert!(!shares_lane(&None, &mac), "自己没宿主时也不去挡别人");
        assert!(!shares_lane(&None, &None), "都管不出来也互不排队");
    }

    async fn lane_hub() -> (crate::hub::Hub, PathBuf) {
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap();
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.editor = Some("workspace-owner".into());
            inner.clients.insert("cron-runner".into(), Outbox::new());
            let dir = data.join("log/bot");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("bots.json"), r#"[{"bot":"cron-runner"}]"#).unwrap();
        }
        (hub, data)
    }

    async fn ask(inner: &mut Inner, text: &str) -> String {
        let mut flags = AskFlags::task(None);
        flags.chat = true;
        inner
            .assign(
                "cron-runner",
                Scope::Room,
                "workspace-owner",
                None,
                text.to_string(),
                flags,
            )
            .unwrap()
    }

    async fn card(inner: &mut Inner, text: &str) -> String {
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        inner
            .assign(
                "cron-runner",
                Scope::Room,
                "workspace-owner",
                None,
                text.to_string(),
                flags,
            )
            .unwrap()
    }

    fn reason(inner: &Inner, id: &str) -> String {
        inner
            .waiting_reason(inner.jobs.get(id).unwrap())
            .unwrap_or_default()
    }

    fn inline_inflight(inner: &mut Inner, id: &str) {
        inner.jobs.get_mut(id).unwrap().life = Life::Inflight;
    }

    /// 一张长对话不许挡住后面的卡：一条真对话占住对话 lane，三张卡照旧排后台槽。
    #[tokio::test]
    async fn one_long_chat_never_blocks_cards() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.scheduling = true;
            // 真对话：没有卡，占住对话 lane 的那一条。
            let chat_id = ask(&mut inner, "聊两句").await;
            inner.jobs.get_mut(&chat_id).unwrap().life = Life::Inflight;
            // 房间一句话进来就建了卡：chat 旗标还挂着，但它排的是卡，不是对话。
            let carded_id = ask(&mut inner, "顺手把这件事跟进一下").await;
            crate::dispatch_log::task::on_job(
                &data,
                &crate::dispatch_log::task::JobEvent {
                    id: &carded_id,
                    from: "workspace-owner",
                    runner: "cron-runner",
                    phase: "Queued",
                    text: "顺手把这件事跟进一下",
                    kind: "managed_task",
                    scope: "Room",
                    ..Default::default()
                },
            )
            .expect("卡应该建起来");
            let text = reason(&inner, &carded_id);
            assert!(
                !text.contains("等待对话任务"),
                "建了卡就该让出对话 lane：{text}"
            );
            for index in 0..3 {
                let id = card(&mut inner, &format!("第 {index} 张卡")).await;
                let text = reason(&inner, &id);
                assert!(
                    !text.contains("等待对话任务"),
                    "第 {index} 张卡被一张对话挡住了：{text}"
                );
            }
            // 交互 lane 跟任务 lane 同容量：前 8 条对话并行，第 9 条才排队。
            for index in 0..7 {
                let id = ask(&mut inner, &format!("第 {index} 句对话")).await;
                inline_inflight(&mut inner, &id);
                let text = reason(&inner, &id);
                assert!(
                    !text.contains("等待对话任务"),
                    "第 {index} 条对话被自己那条挡了：{text}"
                );
            }
            let overflow = ask(&mut inner, "第 8 句对话").await;
            let text = reason(&inner, &overflow);
            assert!(text.contains("等待对话任务"), "{text}");
            assert!(text.contains("对话槽位 8/8"), "{text}");
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
