//! 任务发布投影：把 Hub 的排队/执行状态投影成整表任务快照，合并节流后推给订阅客户端。
//! 调度权仍在 Hub（jobs/scheduler）：这里只读状态做投影与发布，不改队列与任务账本。
//! 投影入口由 `jobs.rs` 的 `send_tasks`/`publish_tasks` 调用；快照构造所需的排队位置、
//! 依赖阻塞与等待原因仍由 Hub 调度侧提供。

use super::*;

/// 整表任务快照的最小推送间隔。快照即便瘦身过也有几百 KB，逐条进度都推一次会把
/// 广域上行占满，对话只能排在后面。期间只保留最新一份，最终态必发。
/// 间隔只压进度类变化；回合表（提交号 → job）一变就立刻发，见 `submission_links`。
const TASK_SNAPSHOT_GAP: std::time::Duration = std::time::Duration::from_secs(5);

/// 快照里的回合表：非空的提交号 → 它这一轮的 job。
/// 客户端（TUI）只能靠这条对应把用户发出的那条消息认到 job 上，进而收掉工作行；
/// 纯对话直达一秒内就答完，若整轮都落在最小推送间隔里，客户端一份带它的快照都收不到。
fn submission_links(pool: &rumi_core::protocol::TaskPool) -> Vec<(String, String)> {
    pool.turns
        .iter()
        .filter(|turn| !turn.submission_id.is_empty())
        .map(|turn| (turn.job_id.clone(), turn.submission_id.clone()))
        .collect()
}

pub(super) struct TaskJobView {
    pub(super) runner: String,
    pub(super) device: String,
    pub(super) priority: i32,
    pub(super) resources: Vec<String>,
    pub(super) waiting: Option<String>,
    pub(super) queue_order: u64,
}

pub(super) struct TaskPublication {
    pub(super) data: PathBuf,
    pub(super) person: String,
    pub(super) out: Outbox,
    pub(super) packed: bool,
    pub(super) jobs: HashMap<String, TaskJobView>,
    pub(super) active: HashMap<String, String>,
    pub(super) pool: rumi_core::protocol::TaskPool,
}

impl TaskPublication {
    pub(super) fn message(&self) -> Result<ServerMsg, String> {
        let mut archived = HashMap::new();
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut tasks = crate::ledger::task::view(&self.data, &rows, &self.person);
        for task in &mut tasks {
            if let Some(id) = self.active.get(&task.id) {
                task.job_id = id.clone();
                task.runner = self.jobs[id].runner.clone();
                task.status = "inflight".into();
            }
            if let Some(job) = self.jobs.get(&task.job_id) {
                task.execution_device = job.device.clone();
                task.priority = job.priority;
                task.resources = job.resources.clone();
                if let Some(waiting) = &job.waiting {
                    task.result = waiting.clone();
                }
                task.queue_order = job.queue_order;
            } else {
                task.queue_order = 0;
            }
            task.todos = crate::ledger::load_plan(&self.data, &task.job_id);
            crate::ledger::task::pause_orphan(task, self.jobs.contains_key(&task.job_id));
            apply_missing_assignee(&self.data, task, &mut archived);
            // 对外只看到一个 rumi：执行器与设备名沉入后台，不进快照。
            task.runner = rumi_core::protocol::RUMI.to_string();
            task.execution_device = String::new();
        }
        if self.packed {
            slim_ended_detail(&mut tasks);
        }
        let mut pool = self.pool.clone();
        for device in &mut pool.devices {
            device.name = rumi_core::protocol::RUMI.to_string();
            device.node = String::new();
        }
        let pool = Some(pool);
        if self.packed {
            if let Some(payload) = rumi_core::protocol::pack_tasks(&tasks, &pool)? {
                return Ok(ServerMsg::TasksPacked { payload });
            }
        }
        Ok(ServerMsg::Tasks { tasks, pool })
    }
}

type PendingPublication = Arc<StdMutex<Option<TaskPublication>>>;

/// 已结案的卡：列表里只要摘要，详情按需再拉。
fn ended_status(status: &str) -> bool {
    status == "done"
}

/// 压缩订阅的是新客户端：列表快照只带摘要。结案卡的详情字段（`steps` 一项就占历史卡的
/// 七成体积）不跟着每条进度重发，打开详情时再按需取 [`ClientMsg::TaskDetail`]。
fn slim_ended_detail(tasks: &mut [rumi_core::protocol::Task]) {
    for task in tasks.iter_mut().filter(|task| ended_status(&task.status)) {
        task.steps = Vec::new();
        task.goal.clear();
        task.scope_note.clear();
        task.no_go.clear();
    }
}

fn apply_missing_assignee(
    data: &std::path::Path,
    task: &mut rumi_core::protocol::Task,
    archived: &mut HashMap<String, bool>,
) {
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return;
    }
    let archived = *archived
        .entry(task.runner.clone())
        .or_insert_with(|| crate::executor::is_archived_name(data, &task.runner));
    if !archived {
        return;
    }
    let marker = crate::ledger::task::MISSING_ASSIGNEE;
    if task.result.contains(marker) {
        return;
    }
    let waiting = task.result.contains("执行者不")
        || task.result.contains("等待执行者")
        || task.result.starts_with("排队：")
        || task.result.trim().is_empty();
    task.result = if waiting {
        if task.status == "queued" || task.result.starts_with("排队：") {
            format!("排队：{marker}")
        } else {
            marker.to_string()
        }
    } else {
        format!(
            "{}
{marker}",
            task.result.trim()
        )
    };
}

pub(super) fn queue_task_publication(snapshot: TaskPublication) {
    struct PublicationGuard {
        pending: &'static StdMutex<HashMap<u64, PendingPublication>>,
        key: u64,
        slot: PendingPublication,
    }

    impl Drop for PublicationGuard {
        fn drop(&mut self) {
            let mut entries = self.pending.lock().unwrap();
            if entries
                .get(&self.key)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                entries.remove(&self.key);
            }
        }
    }

    static PENDING: std::sync::OnceLock<StdMutex<HashMap<u64, PendingPublication>>> =
        std::sync::OnceLock::new();
    let pending = PENDING.get_or_init(StdMutex::default);
    let key = snapshot.out.id;
    let mut entries = pending.lock().unwrap();
    if let Some(slot) = entries.get(&key) {
        *slot.lock().unwrap() = Some(snapshot);
        return;
    }
    let slot = Arc::new(StdMutex::new(Some(snapshot)));
    entries.insert(key, slot.clone());
    drop(entries);
    // Runtime shutdown must not leave a coalescing slot with no publisher.
    let guard = PublicationGuard {
        pending,
        key,
        slot: slot.clone(),
    };
    tokio::spawn(async move {
        let _guard = guard;
        loop {
            let snapshot = { slot.lock().unwrap().take() };
            if let Some(snapshot) = snapshot {
                let links = submission_links(&snapshot.pool);
                let out = snapshot.out.clone();
                let sent = tokio::task::spawn_blocking(move || match snapshot.message() {
                    Ok(message) => match deliver_if_changed(&snapshot.out, &message) {
                        Ok(sent) => sent,
                        Err(error) => {
                            crate::log_err_here(&format!("任务列表发布失败：{error}"));
                            false
                        }
                    },
                    Err(error) => {
                        crate::log_err_here(&format!("任务列表编码失败：{error}"));
                        false
                    }
                })
                .await
                .unwrap_or(false);
                // 连接已关就立刻退槽，别把合并槽留到下一轮（指针复用会串到新连接）。
                if out.is_closed() {
                    pending.lock().unwrap().remove(&key);
                    break;
                }
                // 没变化的那份不占带宽，也就不必等；真发出去一份再按间隔歇。
                // 歇只压进度：回合表一变（新提交认到 job 上、这一轮收尾）就立刻发下一份。
                if sent {
                    let deadline = tokio::time::Instant::now() + TASK_SNAPSHOT_GAP;
                    loop {
                        let urgent = slot
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|next| submission_links(&next.pool) != links);
                        if urgent || tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                    }
                    if out.is_closed() {
                        pending.lock().unwrap().remove(&key);
                        break;
                    }
                }
            }
            let entries = pending.lock().unwrap();
            let more = { slot.lock().unwrap().is_some() };
            if !more {
                let mut entries = entries;
                entries.remove(&key);
                break;
            }
            drop(entries);
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        }
    });
}

/// 没有 tokio runtime 时的同步发布路径：直接编码并投递，不走合并节流。
pub(super) fn publish_now(snapshot: TaskPublication) {
    match snapshot.message() {
        Ok(message) => {
            deliver(&snapshot.out, &message);
        }
        Err(error) => crate::log_err_here(&format!("任务列表编码失败：{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_snapshot_keeps_detail_only_for_open_cards() {
        let task = |id: &str, status: &str| -> rumi_core::protocol::Task {
            serde_json::from_value(serde_json::json!({
                "id": id, "job_id": id, "scope": "room", "from": "alice", "runner": "mac/rumi",
                "title": "标题", "status": status, "result": "", "updated_ms": 1,
                "goal": "目标全文", "scope_note": "范围", "no_go": ["不要动线上"],
                "steps": [{"n": 1, "title": "第一步"}]
            }))
            .unwrap()
        };
        let mut tasks = vec![
            task("done-card", "done"),
            task("done-card-2", "done"),
            task("running-card", "doing"),
        ];
        slim_ended_detail(&mut tasks);

        for ended in &tasks[..2] {
            assert!(ended.steps.is_empty(), "{} 不该带 steps", ended.id);
            assert!(ended.goal.is_empty());
        }
        assert_eq!(tasks[2].steps.len(), 1);
        assert_eq!(tasks[2].goal, "目标全文");
    }

    #[test]
    fn missing_assignee_marker_applies_only_to_archived_runners() {
        let data = std::env::temp_dir().join(format!("rumi-publication-assignee-{}", nid()));
        let dir = data.join("executors").join("gone");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("executor.json"),
            serde_json::json!({"id": "gone", "archived": true}).to_string(),
        )
        .unwrap();
        let task = |runner: &str, status: &str, result: &str| -> rumi_core::protocol::Task {
            serde_json::from_value(serde_json::json!({
                "id": "card", "job_id": "card", "scope": "room", "from": "alice",
                "runner": runner, "title": "标题", "status": status, "result": result,
                "updated_ms": 1
            }))
            .unwrap()
        };
        let marker = crate::ledger::task::MISSING_ASSIGNEE;
        let mut archived = HashMap::new();

        let mut queued = task("gone", "queued", "");
        apply_missing_assignee(&data, &mut queued, &mut archived);
        assert_eq!(queued.result, format!("排队：{marker}"));
        // 已带标记不再重复追加。
        let before = queued.result.clone();
        apply_missing_assignee(&data, &mut queued, &mut archived);
        assert_eq!(queued.result, before);

        let mut concluded = task("gone", "inflight", "已有结论");
        apply_missing_assignee(&data, &mut concluded, &mut archived);
        assert!(concluded.result.contains("已有结论"));
        assert!(concluded.result.contains(marker));

        let mut done = task("gone", "done", "");
        apply_missing_assignee(&data, &mut done, &mut archived);
        assert_eq!(done.result, "");

        let mut live = task("alive", "queued", "");
        apply_missing_assignee(&data, &mut live, &mut archived);
        assert_eq!(live.result, "");

        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn message_projects_inflight_override_and_pauses_orphans() {
        let data = std::env::temp_dir().join(format!("rumi-publication-message-{}", nid()));
        crate::ledger::persist_meta(
            &data, "live-card", "alice", "mac/rumi", "queued", "在跑的卡", "", 100, "", "task",
            "room", "",
        );
        crate::ledger::persist_meta(
            &data, "orphan-card", "alice", "mac/rumi", "running", "失联的卡", "", 100, "", "task",
            "room", "",
        );
        let stopped = crate::ledger::task::TaskRecord {
            id: "stopped-card".into(),
            title: "已停止的卡".into(),
            scope: "room".into(),
            status: crate::ledger::task::TaskStatus::Todo,
            result: rumi_core::protocol::STOPPED.into(),
            source: crate::ledger::task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        crate::ledger::task::save(&data, &stopped).unwrap();
        let waiting = crate::ledger::task::TaskRecord {
            id: "deferred-card".into(),
            title: "等自动复查的卡".into(),
            goal: "等自动复查的卡".into(),
            scope: "room".into(),
            dispatch_id: "deferred-job".into(),
            status: crate::ledger::task::TaskStatus::Doing,
            result: "上一轮的结论".into(),
            deferred: Some(crate::ledger::task::DeferredFollowUp {
                work_id: "w1".into(),
                check_tool: "status".into(),
                check_args: serde_json::json!({}),
                done_when: "构建完成".into(),
                result_hint: String::new(),
                next_check_at_ms: 9_999_999_999_999,
                interval_ms: 1_800_000,
                deadline_ms: None,
                max_checks: 5,
                attempts: 1,
                probe_fingerprint: None,
                last_probe_at_ms: None,
                on_blocked: String::new(),
                last_dispatch_fail_ms: None,
                dispatch_fail_since_ms: None,
                dispatch_fail_streak: 0,
            }),
            source: crate::ledger::task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        crate::ledger::task::save(&data, &waiting).unwrap();
        let mut jobs = HashMap::new();
        jobs.insert(
            "live-job".to_string(),
            TaskJobView {
                runner: "mac/copilot".into(),
                device: "studio".into(),
                priority: 7,
                resources: vec!["git".into()],
                waiting: None,
                queue_order: 0,
            },
        );
        let mut active = HashMap::new();
        active.insert("live-card".to_string(), "live-job".to_string());
        let snapshot = TaskPublication {
            data: data.clone(),
            person: "alice".into(),
            out: Outbox::new(),
            packed: false,
            jobs,
            active,
            pool: rumi_core::protocol::TaskPool {
                slots: Vec::new(),
                devices: Vec::new(),
                queued: 0,
                turns: Vec::new(),
            },
        };
        let ServerMsg::Tasks { tasks, .. } = snapshot.message().unwrap() else {
            panic!("期望未压缩快照");
        };
        let live = tasks.iter().find(|task| task.id == "live-card").unwrap();
        assert_eq!(live.status, "inflight");
        assert_eq!(live.job_id, "live-job");
        // 对外投影只露 rumi，执行器与设备名沉入后台。
        assert_eq!(live.runner, rumi_core::protocol::RUMI);
        assert_eq!(live.execution_device, "");
        assert_eq!(live.priority, 7);
        assert_eq!(live.resources, vec!["git".to_string()]);

        let orphan = tasks.iter().find(|task| task.id == "orphan-card").unwrap();
        assert_eq!(orphan.status, "doing");
        assert_eq!(orphan.result, crate::ledger::task::ORPHAN_NOTE);

        // 挂着自动复查的 doing 卡不是孤卡：不盖 ORPHAN_NOTE，等待信息原样带出。
        let waiting = tasks
            .iter()
            .find(|task| task.id == "deferred-card")
            .unwrap();
        assert_eq!(waiting.status, "doing");
        assert_eq!(waiting.result, "上一轮的结论");
        assert!(waiting.deferred.is_some(), "快照要带出 deferred 等待信息");

        // 停止后回到待办的卡：没活 job 也不会被孤卡投影抬成 doing。
        let stopped = tasks.iter().find(|task| task.id == "stopped-card").unwrap();
        assert_eq!(stopped.status, "todo");
        assert_eq!(stopped.result, rumi_core::protocol::STOPPED);

        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_coalesces_to_latest_snapshot_per_client() {
        let data = std::env::temp_dir().join(format!("rumi-publication-coalesce-{}", nid()));
        crate::ledger::persist_meta(
            &data, "card", "alice", "mac/rumi", "queued", "卡", "", 100, "", "task", "room", "",
        );
        let out = Outbox::new();
        let base = || TaskPublication {
            data: data.clone(),
            person: "alice".into(),
            out: out.clone(),
            packed: false,
            jobs: HashMap::new(),
            active: HashMap::new(),
            pool: rumi_core::protocol::TaskPool {
                slots: Vec::new(),
                devices: Vec::new(),
                queued: 0,
                turns: Vec::new(),
            },
        };
        // 第一份没有 job：卡停在 todo；最新一份带 job，内容不同。
        queue_task_publication(base());
        let mut latest = base();
        latest.jobs.insert(
            "card".to_string(),
            TaskJobView {
                runner: "mac/rumi".into(),
                device: "studio".into(),
                priority: 0,
                resources: Vec::new(),
                waiting: Some("排队：等待调度派发".into()),
                queue_order: 1,
            },
        );
        queue_task_publication(latest);
        // 当前线程 runtime 下发布器尚未运行，合并槽已被最新一份覆盖。
        tokio::task::yield_now().await;
        for _ in 0..50 {
            if !out.inner.lock().unwrap().q.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(out.inner.lock().unwrap().q.len(), 1);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn closed_client_does_not_delay_a_new_clients_snapshot() {
        let data = std::env::temp_dir().join(format!("rumi-publication-reconnect-{}", nid()));
        crate::ledger::persist_meta(
            &data, "card", "alice", "mac/rumi", "queued", "卡", "", 100, "", "task", "room", "",
        );
        let snapshot = |out: Outbox| TaskPublication {
            data: data.clone(),
            person: "alice".into(),
            out,
            packed: false,
            jobs: HashMap::new(),
            active: HashMap::new(),
            pool: rumi_core::protocol::TaskPool {
                slots: Vec::new(),
                devices: Vec::new(),
                queued: 0,
                turns: Vec::new(),
            },
        };
        let old = Outbox::new();
        let new = Outbox::new();
        assert_ne!(old.id, new.id, "连接标识必须唯一，不能靠 Arc 指针");
        queue_task_publication(snapshot(old.clone()));
        // 等旧连接收到一份，发布器进入节流间隔。
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !old.inner.lock().unwrap().q.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        old.close();
        // 旧连接已关：新连接的首份快照不该被旧发布器的间隔拖住。
        queue_task_publication(snapshot(new.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !new.inner.lock().unwrap().q.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("新连接应 promptly 收到任务快照");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn new_submission_turn_skips_the_snapshot_gap() {
        let data = std::env::temp_dir().join(format!("rumi-publication-turn-link-{}", nid()));
        crate::ledger::persist_meta(
            &data, "card", "alice", "mac/rumi", "queued", "卡", "", 100, "", "task", "room", "",
        );
        let out = Outbox::new();
        let snapshot = |turns: Vec<rumi_core::protocol::LiveTurn>| TaskPublication {
            data: data.clone(),
            person: "alice".into(),
            out: out.clone(),
            packed: false,
            jobs: HashMap::new(),
            active: HashMap::new(),
            pool: rumi_core::protocol::TaskPool {
                slots: Vec::new(),
                devices: Vec::new(),
                queued: 0,
                turns,
            },
        };
        let wait = |want: usize| {
            let out = out.clone();
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        if out.inner.lock().unwrap().q.len() >= want {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
            }
        };
        // 先送一份没有回合的快照，发布器随后进入最小推送间隔。
        queue_task_publication(snapshot(Vec::new()));
        wait(1).await.expect("首份快照要发出去");
        // 纯对话一秒内就问完答完：这条「提交号 → 这一轮」的对应不能等满间隔。
        // 快照槽只留最新一份，所以直接看排进去的那份带没带上这条对应。
        queue_task_publication(snapshot(vec![rumi_core::protocol::LiveTurn {
            job_id: "1a2b-7".into(),
            submission_id: "chat-v1-1-ff".into(),
        }]));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let linked = out.inner.lock().unwrap().q.iter().any(|item| {
                    String::from_utf8_lossy(&item.frame).contains("chat-v1-1-ff")
                });
                if linked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("新提交的回合表要立刻发出去，不能等满间隔");
        std::fs::remove_dir_all(data).unwrap();
    }
}
