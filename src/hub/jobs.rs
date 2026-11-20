//! Hub jobs responsibility.
//! Continue 仅更新任务状态并续派，不向房间发布终态正文或续跑提示。

#[cfg(test)]
#[path = "jobs_control_tests.rs"]
mod control_tests;
#[cfg(test)]
#[path = "jobs_pending_tests.rs"]
mod pending_tests;

const DISCONNECTED: &str = "断线取消";
const CONTINUE_BACKOFF_BASE_MS: u64 = 1_500;
const CONTINUE_BACKOFF_MAX_MS: u64 = 15_000;
const RUNNER_HEARTBEAT_LEASE_MS: u64 = 180_000;
use super::*;

struct TaskJobView {
    runner: String,
    device: String,
    priority: i32,
    resources: Vec<String>,
    waiting: Option<String>,
    queue_order: u64,
}

struct TaskPublication {
    data: PathBuf,
    person: String,
    out: Outbox,
    jobs: HashMap<String, TaskJobView>,
    active: HashMap<String, String>,
    pool: crate::protocol::TaskPool,
}

impl TaskPublication {
    fn message(&self) -> ServerMsg {
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut tasks = crate::jobs::task::view(&self.data, &rows, &self.person);
        for task in &mut tasks {
            if let Some(id) = self.active.get(&task.id) {
                task.job_id = id.clone();
                task.runner = self.jobs[id].runner.clone();
                task.status = "inflight".into();
            }
            if let Some(job) = self.jobs.get(&task.job_id) {
                if job
                    .waiting
                    .as_ref()
                    .is_some_and(|reason| reason.starts_with("排队：等待 AIDE 会话"))
                {
                    task.status = "waiting".into();
                }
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
            task.todos = crate::jobs::load_plan(&self.data, &task.job_id);
            crate::jobs::task::pause_orphan(task, self.jobs.contains_key(&task.job_id));
        }
        ServerMsg::Tasks {
            tasks,
            pool: Some(self.pool.clone()),
        }
    }
}

type PendingPublication = Arc<StdMutex<Option<TaskPublication>>>;

#[derive(Clone)]
pub(super) struct MainRepoGuard {
    repo: PathBuf,
    status: String,
}

fn queued_waiting_from_status(status: &str) -> Option<String> {
    let marker = "（排队中：";
    let (_, rest) = status.split_once(marker)?;
    Some(rest.trim_end_matches('）').to_string())
}

fn queue_task_publication(snapshot: TaskPublication) {
    static PENDING: std::sync::OnceLock<StdMutex<HashMap<usize, PendingPublication>>> =
        std::sync::OnceLock::new();
    let pending = PENDING.get_or_init(StdMutex::default);
    let key = Arc::as_ptr(&snapshot.out.inner) as usize;
    let mut entries = pending.lock().unwrap();
    if let Some(slot) = entries.get(&key) {
        *slot.lock().unwrap() = Some(snapshot);
        return;
    }
    let slot = Arc::new(StdMutex::new(Some(snapshot)));
    entries.insert(key, slot.clone());
    drop(entries);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            let snapshot = slot.lock().unwrap().take().unwrap();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                let message = snapshot.message();
                deliver(&snapshot.out, &message);
            })
            .await
            {
                crate::log_err_here(&format!("任务列表发布失败：{error}"));
            }
            let mut entries = pending.lock().unwrap();
            if slot.lock().unwrap().is_none() {
                entries.remove(&key);
                break;
            }
        }
    });
}

fn disconnect_pause_note(job: &Job, ts: u64) -> String {
    let device = if job.execution_device.trim().is_empty() {
        "未知设备"
    } else {
        job.execution_device.trim()
    };
    format!(
        "{}（断线设备：{}；时间戳：{}）",
        crate::jobs::task::DISCONNECT_NOTE,
        device,
        ts
    )
}

fn task_owner(data: &Path, job: &Job) -> Option<String> {
    crate::jobs::task::owner(data, &job.id)
        .or_else(|| (job.task || job.managed).then(|| job.id.clone()))
}

fn looks_like_code_delivery(full: &str) -> bool {
    let text = crate::agent::job_loop::public_text(full);
    let lower = text.to_lowercase();
    if !(text.contains("改动路径")
        || text.contains("修改文件")
        || text.contains("实际改动")
        || lower.contains("changes"))
    {
        return false;
    }
    text.lines().map(str::trim).any(|line| {
        let trimmed = line
            .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | ' '))
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')
            .trim();
        if trimmed.is_empty() {
            return false;
        }
        let looks_path = (trimmed.contains('/') || trimmed.contains('\\'))
            && trimmed.chars().any(|c| c.is_ascii_alphabetic())
            && trimmed.contains('.');
        looks_path
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
            && !trimmed.starts_with("RUMI_")
    })
}

fn fix_card_auto_finalize_prompt(task_id: &str, error: &str) -> String {
    format!(
        "该任务尚未满足“提交并推 main 才算完成”：{error}。\n\
按机制自动收尾，不要直接 done：\n\
1) 在本卡独立 worktree 修改；主仓目录只 pull/build，不重启，不夹带他人改动，仅提交本卡改动。\n\
2) 中文提交信息必须含任务卡号 {task_id} 与一句验收结论。\n\
3) 先 fetch 并 rebase origin/main；保留他人脏改动，不自动 stash；非快进先核实再恢复，禁止 force push。\n\
4) 执行本卡定向测试与 cargo build。\n\
5) 推送 git push origin HEAD:main；未推送不得标 done。\n\
6) 在结果回写提交 sha 与文件清单，并追加：RUMI_COMMIT {{\"sha\":\"<commit>\",\"message\":\"<subject>\",\"files\":[\"<path>\"]}}。\n\
如任一步骤失败：输出明确失败原因并用 blocked 收口（不判 done，不空转续跑）。"
    )
}

fn is_fix_card_closeout(job: &Job) -> bool {
    job.edit
        && job.rumi
        && !job.chat
        && !job.foreground
        && job.review_of.is_empty()
        && job.goal.contains("【修复卡】")
        && super::scheduler::is_rumi_repo_edit_request(&job.goal)
}

fn is_rumi_repo_edit_job(job: &Job) -> bool {
    job.edit
        && job.rumi
        && !job.chat
        && job.review_of.is_empty()
        && super::scheduler::is_rumi_repo_edit_request(&job.goal)
}

#[derive(Default, Serialize, Deserialize)]
struct FixCardCloseout {
    evidence: Vec<String>,
    empty_rounds: u32,
}

impl FixCardCloseout {
    fn observe(&mut self, evidence: Vec<String>) {
        let changed = evidence.iter().any(|item| !self.evidence.contains(item));
        self.empty_rounds = if changed {
            0
        } else {
            self.empty_rounds.saturating_add(1)
        };
        for item in evidence {
            if !self.evidence.contains(&item) {
                self.evidence.push(item);
            }
        }
    }
}

impl Inner {
    fn prepare_main_repo_guard(&self, job: &Job) -> Result<Option<MainRepoGuard>, String> {
        if !is_rumi_repo_edit_job(job) {
            return Ok(None);
        }
        let Some(repo) = self
            .mounts
            .get(&job.runner)
            .filter(|mount| !mount.cwd.is_empty())
            .map(|mount| PathBuf::from(&mount.cwd))
        else {
            return Ok(None);
        };
        let branch = self
            .fix_card_git(&repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok_or("读取主仓分支失败".to_string())?;
        let branch = String::from_utf8_lossy(&branch).trim().to_string();
        if branch != "main" {
            return Err(format!(
                "主仓目录守卫拒绝执行：{} 当前分支是 {branch}，要求为 main",
                repo.display()
            ));
        }
        let status = self
            .fix_card_git(&repo, &["status", "--porcelain", "--untracked-files=all"])
            .ok_or("读取主仓工作区状态失败".to_string())?;
        Ok(Some(MainRepoGuard {
            repo,
            status: String::from_utf8_lossy(&status).into_owned(),
        }))
    }

    fn main_repo_guard_violation(&self, guard: &MainRepoGuard) -> Option<String> {
        let branch =
            self.fix_card_git(&guard.repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        let branch = String::from_utf8_lossy(&branch).trim().to_string();
        if branch != "main" {
            return Some(format!(
                "{} 分支由 main 变为 {branch}",
                guard.repo.display()
            ));
        }
        let status = self.fix_card_git(
            &guard.repo,
            &["status", "--porcelain", "--untracked-files=all"],
        )?;
        let status = String::from_utf8_lossy(&status).into_owned();
        if status != guard.status {
            return Some(format!("{} 工作区在执行前后发生变化", guard.repo.display()));
        }
        None
    }

    fn fix_card_repo(&self, job: &Job) -> Option<PathBuf> {
        self.mounts
            .get(&job.runner)
            .filter(|mount| !mount.cwd.is_empty())
            .map(|mount| PathBuf::from(&mount.cwd))
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|cwd| crate::client::device::resolved_update_repo(&cwd))
            })
    }

    fn fix_card_git(&self, repo: &Path, args: &[&str]) -> Option<Vec<u8>> {
        match std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
        {
            Ok(output) if output.status.success() => Some(output.stdout),
            Ok(output) => {
                crate::log_err(
                    &self.data,
                    &format!(
                        "修复卡 Git 核验未通过：{}（{}）",
                        args.join(" "),
                        output.status
                    ),
                );
                None
            }
            Err(error) => {
                crate::log_err(&self.data, &format!("修复卡 Git 核验无法执行：{error}"));
                None
            }
        }
    }

    fn enforce_fix_card_closeout(
        &mut self,
        job: &Job,
        phase: Phase,
        full: &str,
        verdict: crate::agent::job_loop::Verdict,
    ) -> (crate::agent::job_loop::Verdict, bool) {
        use crate::agent::job_loop::Verdict;
        if phase != Phase::Done
            || !is_fix_card_closeout(job)
            || !matches!(
                verdict,
                Verdict::Pass | Verdict::Accept | Verdict::Continue { .. }
            )
        {
            return (verdict, false);
        }
        let Some(mut record) = self.task_record_for_gate(job) else {
            return (verdict, false);
        };
        crate::jobs::task::apply_commit_receipt_from_result(&mut record, full);
        let repo = self.fix_card_repo(job);
        let receipt = repo
            .as_ref()
            .ok_or_else(|| "无法定位执行仓库".to_string())
            .and_then(|repo| {
                crate::repo_policy::verify_commit(
                    repo,
                    &record.id,
                    &record.commit_sha,
                    &record.commit_message,
                    &record.commit_files,
                )
            });
        if receipt.is_ok() {
            return (Verdict::Accept, false);
        }
        let (task, checkpoint) = match verdict {
            Verdict::Continue { task, checkpoint } => (task, checkpoint),
            Verdict::Pass | Verdict::Accept => (
                fix_card_auto_finalize_prompt(&record.id, &receipt.unwrap_err()),
                crate::agent::job_loop::Checkpoint::default(),
            ),
            other => return (other, false),
        };
        let previous = crate::jobs::task::read_log(&self.data, &record.id)
            .into_iter()
            .rev()
            .find(|line| line["event"] == "fix_card_closeout");
        if previous.is_none() && !task.starts_with("该任务尚未满足“提交并推 main 才算完成”")
        {
            return (Verdict::Continue { task, checkpoint }, false);
        }
        let mut state: FixCardCloseout = match previous.as_ref() {
            Some(line) => match serde_json::from_str(line["note"].as_str().unwrap_or("")) {
                Ok(state) => state,
                Err(error) => {
                    self.review_error(&job.asker, &format!("收尾证据记录无法读取：{error}"));
                    return (
                        Verdict::Blocked {
                            reason: format!("收尾证据记录无法读取：{error}"),
                        },
                        true,
                    );
                }
            },
            None => FixCardCloseout::default(),
        };
        let mut evidence = Vec::new();
        if !record.commit_sha.is_empty() {
            evidence.push(format!("commit:{}", record.commit_sha));
        }
        for line in full.lines() {
            if let Some(report) = line.trim().strip_prefix(crate::evidence::MARK) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(report) {
                    if value["version"].as_str().is_some_and(|v| !v.is_empty()) {
                        evidence.push(
                            serde_json::json!({
                                "source": value["source"], "object": value["object"],
                                "version": value["version"], "summary": value["summary"]
                            })
                            .to_string(),
                        );
                    }
                }
            }
        }
        let mut results = record.acceptance_result.clone();
        if let Ok(Some(reported)) = crate::agent::job_loop::acceptance_results(full) {
            results.extend(reported);
        }
        for result in results {
            if !result.evidence.trim().is_empty() {
                evidence.push(
                    serde_json::json!({
                        "text": result.text, "result": result.result,
                        "evidence": result.evidence
                    })
                    .to_string(),
                );
            }
        }
        if let Some(repo) = repo.as_ref() {
            if let Some(head) = self.fix_card_git(repo, &["rev-parse", "HEAD"]) {
                evidence.push(format!("head:{}", String::from_utf8_lossy(&head).trim()));
            }
            // A changed working tree counts; tool calls and rewritten prose do not.
            if let Some(diff) = self.fix_card_git(repo, &["diff", "--no-ext-diff", "HEAD", "--"]) {
                use std::hash::{Hash, Hasher};
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                diff.hash(&mut hash);
                evidence.push(format!("diff:{:x}", hash.finish()));
            }
        }
        if previous.is_none() {
            state.evidence = evidence;
        } else {
            state.observe(evidence);
        }
        let note = match serde_json::to_string(&state) {
            Ok(note) => note,
            Err(error) => {
                self.review_error(&job.asker, &format!("收尾证据记录无法序列化：{error}"));
                return (
                    Verdict::Blocked {
                        reason: format!("收尾证据记录无法序列化：{error}"),
                    },
                    true,
                );
            }
        };
        crate::jobs::task::append_log(
            &self.data,
            &record.id,
            "fix_card_closeout",
            None,
            &job.id,
            &note,
        );
        if state.empty_rounds >= 2 {
            return (Verdict::Blocked {
                reason: "停止自动续跑：修复卡收尾连续两轮无新证据（无新提交、无新测试结果、无新改动），保留原验收与未完成事项。".into(),
            }, true);
        }
        let task = if previous.is_some() {
            format!("沿用已下发的收尾规则，不重复模板。当前缺项：{}。仅补充新提交、测试结果或实际改动证据；无新证据不得重复续跑。", task.lines().next().unwrap_or("原验收尚未通过"))
        } else {
            task
        };
        (Verdict::Continue { task, checkpoint }, false)
    }

    fn task_inflight_alive(&self, task_id: &str, device: Option<&str>) -> bool {
        self.jobs.values().any(|job| {
            if !matches!(job.life, Life::Inflight | Life::Queued) || job.foreground || job.chat {
                return false;
            }
            if task_owner(&self.data, job).as_deref() != Some(task_id) {
                return false;
            }
            let Some(want_device) = device else {
                return true;
            };
            let actual = if job.execution_device.trim().is_empty() {
                self.seats
                    .get(&job.host)
                    .map(|seat| seat.device.as_str())
                    .unwrap_or_default()
            } else {
                job.execution_device.as_str()
            };
            actual == want_device
        })
    }

    fn hold_task_queue(&mut self, task_id: &str) -> bool {
        let mut changed = false;
        for job in self.jobs.values_mut() {
            if job.life != Life::Queued
                || job.foreground
                || job.chat
                || job.held
                || task_owner(&self.data, job).as_deref() != Some(task_id)
            {
                continue;
            }
            job.held = true;
            changed = true;
        }
        changed
    }

    fn latest_row_ts(&self, job_id: &str) -> Option<u64> {
        crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: Some(job_id.to_string()),
                limit: 1,
            },
        )
        .into_iter()
        .next()
        .map(|row| row.updated_ms)
    }

    fn latest_liveness_ts(&self, job: &Job) -> u64 {
        let progress = self.latest_row_ts(&job.id).unwrap_or(0);
        progress.max(job.heartbeat_ms).max(job.accepted_ms)
    }

    pub(super) fn reconcile_running_task_liveness(
        &mut self,
        device: Option<&str>,
        now: u64,
    ) -> bool {
        let stale_inflight: Vec<String> = self
            .jobs
            .values()
            .filter(|job| {
                if job.life != Life::Inflight
                    || job.foreground
                    || job.chat
                    || !(job.task || job.managed)
                {
                    return false;
                }
                if let Some(want) = device {
                    let actual = if job.execution_device.trim().is_empty() {
                        self.seats
                            .get(&job.host)
                            .map(|seat| seat.device.as_str())
                            .unwrap_or_default()
                    } else {
                        job.execution_device.as_str()
                    };
                    if actual != want {
                        return false;
                    }
                }
                let last = self.latest_liveness_ts(job);
                now.saturating_sub(last) > RUNNER_HEARTBEAT_LEASE_MS
            })
            .map(|job| job.id.clone())
            .collect();

        let mut changed = false;
        let mut queue_changed = false;
        for job_id in stale_inflight {
            let Some(job) = self.jobs.remove(&job_id) else {
                continue;
            };
            if let Some(task_id) = task_owner(&self.data, &job) {
                queue_changed |= self.hold_task_queue(&task_id);
                let _ = crate::jobs::task::mark_paused_with_reason(
                    &self.data,
                    &task_id,
                    crate::jobs::task::EXECUTION_LOST_NOTE,
                );
            }
            self.archive(&job, "paused", crate::jobs::task::EXECUTION_LOST_NOTE);
            changed = true;
        }

        let records = crate::jobs::task::matching(&self.data, |record| {
            !record.deleted && record.status == crate::jobs::task::TaskStatus::Running
        });
        for record in records {
            if let Some(want) = device {
                if record.execution_device.trim() != want {
                    continue;
                }
            }
            if !record.pending.is_empty() || self.task_inflight_alive(&record.id, device) {
                continue;
            }
            if crate::jobs::task::mark_paused_with_reason(
                &self.data,
                &record.id,
                crate::jobs::task::EXECUTION_LOST_NOTE,
            ) {
                queue_changed |= self.hold_task_queue(&record.id);
                changed = true;
            }
        }
        if queue_changed {
            if let Err(error) = self.save_queue() {
                crate::log_err(
                    &self.data,
                    &format!("孤儿任务暂停后队列持久化失败：{error}"),
                );
            }
        }
        changed
    }
}

/// 只在 hub 启动后做一次。不可放进每次 settle/cron：会全量拉取 job 档案并在任务视图里走根节点，单线程运行时被占满后新登录全部超时。
pub(super) fn project_paused_task_jobs(data: &std::path::Path) {
    let rows = crate::jobs::query(
        data,
        &crate::jobs::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    if rows.is_empty() {
        return;
    }
    let records = crate::jobs::task::matching(data, |record| {
        !record.deleted && record.status == crate::jobs::task::TaskStatus::Paused
    });
    if records.is_empty() {
        return;
    }
    let mut views: HashMap<String, Vec<crate::protocol::Task>> = HashMap::new();
    for record in records {
        if record.status != crate::jobs::task::TaskStatus::Paused {
            continue;
        }
        let person = record.source.from.trim();
        if person.is_empty() {
            continue;
        }
        let tasks = views
            .entry(person.to_string())
            .or_insert_with(|| crate::jobs::task::view(data, &rows, person));
        let Some(task) = tasks.iter().find(|task| task.id == record.id) else {
            continue;
        };
        let Some(row) = rows.iter().find(|row| row.id == task.job_id) else {
            continue;
        };
        if !matches!(
            row.phase.as_str(),
            "queued" | "inflight" | "running" | "continue" | "handoff"
        ) {
            continue;
        }
        let result = if record.result.trim().is_empty() {
            crate::jobs::task::ORPHAN_NOTE.to_string()
        } else {
            record.result.clone()
        };
        crate::jobs::persist_meta(
            data,
            &row.id,
            &row.from,
            &row.runner,
            "paused",
            &row.task,
            &result,
            now_ms(),
            &row.parent,
            row.iter,
            &row.kind,
            &row.scope,
            &row.submission_id,
        );
    }
}

impl Inner {
    fn is_progress_job(&self, job: &Job) -> bool {
        job.review_of.is_empty()
            && job.images.is_empty()
            && (self.is_progress_query(&job.asker, job.scope, &job.text)
                || self.is_progress_query(&job.asker, job.scope, &job.goal))
    }

    fn is_progress_query(&self, asker: &str, scope: Scope, text: &str) -> bool {
        let Some(reference) = crate::agent::job_loop::progress_query_reference(text) else {
            return false;
        };
        self.jobs.values().any(|job| {
            (job.task || job.managed)
                && job.scope == scope
                && (scope == Scope::Room || job.asker == asker)
                && [job.id.as_str(), job.goal.as_str()].contains(&reference)
        }) || crate::jobs::task::list(&self.data).iter().any(|record| {
            record.scope == if scope == Scope::Room { "room" } else { "dm" }
                && (scope == Scope::Room || record.source.from == asker)
                && [
                    record.id.as_str(),
                    record.title.as_str(),
                    record.goal.as_str(),
                ]
                .contains(&reference)
        })
    }

    pub(super) fn status_event(job: &Job) -> ServerMsg {
        ServerMsg::Prog {
            job_id: job.id.clone(),
            scope: job.scope,
            asker: job.asker.clone(),
            runner: shown_runner(job),
            to: job.to.clone(),
            phase: Phase::Thinking,
            text: job.status.clone(),
            ts: now_ms(),
        }
    }

    pub(super) fn update_status(&mut self, id: &str, text: String) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        job.status = text;
        let msg = Self::status_event(job);
        let watch = job.watch.clone();
        self.relay_prog(&msg, watch.as_deref());
    }

    pub(super) fn duplicate_submission(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        images: &[Image],
        submission_id: &str,
    ) -> bool {
        const RECENT_MS: u64 = 60_000;
        let duplicate = self.jobs.values().any(|job| {
            job.life == Life::Inflight
                && shown_runner(job) == runner
                && job.scope == scope
                && (scope == Scope::Room || (job.asker == asker && job.to.as_deref() == to))
                && job.text == text
                && job.images == images
                && job.accepted_ms != 0
                && now_ms().saturating_sub(job.accepted_ms) < RECENT_MS
        });
        if duplicate {
            // A rejected submission is not an alias or continuation of the existing job.
            self.publish(
                &ServerMsg::Prog {
                    job_id: submission_id.into(),
                    scope,
                    asker: asker.into(),
                    runner: runner.into(),
                    to: to.map(str::to_string),
                    phase: Phase::Done,
                    text: format!("{runner} 已有相同任务在处理（本句未派发）"),
                    ts: now_ms(),
                },
                None,
            );
        }
        duplicate
    }

    pub(super) fn relay_prog(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        if matches!(msg, ServerMsg::Prog { job_id, .. }
            if self.jobs.get(job_id).is_some_and(|job| !job.review_of.is_empty()))
        {
            return;
        }
        let ServerMsg::Prog {
            scope,
            asker,
            runner,
            to,
            ..
        } = msg
        else {
            return;
        };
        if *scope == Scope::Room {
            self.fanout(msg, None);
            return;
        }
        self.send_person(runner, msg);
        if asker != runner {
            self.send_person(asker, msg);
        }
        if let Some(to) = to {
            if to != runner && to != asker {
                self.send_person(to, msg);
            }
        }
        if let Some(w) = watch {
            if w != runner && w != asker && to.as_deref() != Some(w) {
                self.send_to(w, msg);
            }
        }
    }

    pub(super) fn note_fallback_reason(&mut self, job_id: &str, reason: &str) {
        let reason = reason.trim();
        if reason.is_empty() {
            return;
        }
        let status = self
            .jobs
            .get(job_id)
            .map(|job| format!("{}；{reason}", shown_runner(job)))
            .unwrap_or_else(|| reason.to_string());
        crate::jobs::task::on_progress(&self.data, job_id, reason);
        self.update_status(job_id, status);
    }

    /// 追加到 log/jobs。不改房间、不改 log/chat、不改 hist.json。

    pub(super) fn find_line(&self, id: &str) -> Option<Hist> {
        let hit = |item: &&Hist| matches!(item, Hist::Msg { id: found, .. } if found == id);
        self.room.iter().find(hit).cloned().or_else(|| {
            self.dms
                .values()
                .flat_map(|log| log.iter())
                .find(hit)
                .cloned()
        })
    }

    pub(super) fn replay_line(&mut self, name: &str, id: &str) -> bool {
        if let Some(job) = self.jobs.values().find(|job| job.submission_id == id) {
            let fallback = ServerMsg::Msg {
                id: id.into(),
                scope: job.scope,
                from: job.asker.clone(),
                to: job.to.clone(),
                text: image_caption(&job.text, &job.images),
                ts: now_ms(),
            };
            let msg = self
                .find_line(id)
                .as_ref()
                .and_then(stored_msg)
                .unwrap_or(fallback);
            let status = (!job.status.is_empty() && job.review_of.is_empty())
                .then(|| Self::status_event(job));
            self.send_to(name, &msg);
            if let Some(status) = status {
                self.send_to(name, &status);
            }
            return true;
        }
        let Some(item) = self.find_line(id) else {
            return false;
        };
        if let Some(msg) = stored_msg(&item) {
            self.send_to(name, &msg);
            true
        } else {
            false
        }
    }

    pub(super) fn remember_job(&self, id: &str, phase: &str, result: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let waiting = (phase == "queued" && result.is_empty())
            .then(|| self.waiting_reason(job))
            .flatten();
        self.archive(job, phase, waiting.as_deref().unwrap_or(result));
    }

    pub(super) fn touch_job_progress(&self, job: &Job, ts: u64) {
        if self.is_progress_job(job) {
            return;
        }
        let kind = if job.managed {
            "managed_task"
        } else if !job.review_of.is_empty() {
            "review"
        } else if job.task {
            "task"
        } else {
            ""
        };
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        crate::jobs::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &shown_runner(job),
            "inflight",
            &job.text,
            "",
            ts,
            &job.parent,
            job.iter,
            kind,
            scope,
            &job.submission_id,
        );
    }

    pub(super) fn archive(&self, job: &Job, phase: &str, result: &str) {
        let ts = now_ms();
        let kind = if job.managed {
            "managed_task"
        } else if !job.review_of.is_empty() {
            "review"
        } else if job.task {
            "task"
        } else {
            ""
        };
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        let runner = shown_runner(job);
        let isolated_stop = job.isolated_stop
            && result == STOPPED
            && crate::jobs::task::owner(&self.data, &job.id).is_some_and(|owner| {
                self.jobs.values().any(|other| {
                    other.id != job.id
                        && crate::jobs::task::owner(&self.data, &other.id).as_ref() == Some(&owner)
                })
            });
        let record = (!self.is_progress_job(job) && !isolated_stop)
            .then(|| {
                crate::jobs::task::on_job(
                    &self.data,
                    &crate::jobs::task::JobEvent {
                        id: &job.id,
                        parent: &job.parent,
                        from: &job.asker,
                        runner: &runner,
                        execution_device: &job.execution_device,
                        phase,
                        text: &job.text,
                        result,
                        kind,
                        scope,
                        submission_id: &job.submission_id,
                        review: !job.review_of.is_empty(),
                        ts,
                    },
                )
            })
            .flatten();
        if let Some(mut record) = record {
            if phase == "queued"
                && self.jobs.values().any(|other| {
                    other.id != job.id
                        && other.life == Life::Inflight
                        && !other.foreground
                        && crate::jobs::task::owner(&self.data, &other.id).as_deref()
                            == Some(&record.id)
                })
            {
                record.status = crate::jobs::task::TaskStatus::Running;
            }
            record.priority = job.priority;
            record.resources = job.resources.clone();
            record.depends_on = job.depends_on.clone();
            record.queue_seq = job.seq;
            if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                crate::log_err(&self.data, &format!("任务调度信息保存失败：{error}"));
            }
        }
        crate::jobs::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &runner,
            phase,
            &job.text,
            result,
            ts,
            &job.parent,
            job.iter,
            kind,
            scope,
            &job.submission_id,
        );
        // 普通对话进行中也列在 tasks 里，结束时要撤下，所以每次都推。
        self.publish_tasks();
    }

    pub(super) fn send_tasks(&self, name: &str) {
        if let Some(snapshot) = self.task_publication(name) {
            if tokio::runtime::Handle::try_current().is_ok() {
                queue_task_publication(snapshot);
            } else {
                deliver(&snapshot.out, &snapshot.message());
            }
        }
    }

    fn task_publication(&self, name: &str) -> Option<TaskPublication> {
        let out = self.clients.get(name)?.clone();
        let person = self.person_of(name);
        let mut active = HashMap::new();
        let jobs = self
            .jobs
            .iter()
            .map(|(id, job)| {
                if job.life == Life::Inflight && !job.foreground && !job.chat {
                    if let Some(owner) = crate::jobs::task::owner(&self.data, id) {
                        active.insert(owner, id.clone());
                    }
                }
                (
                    id.clone(),
                    TaskJobView {
                        runner: shown_runner(job),
                        device: job.execution_device.clone(),
                        priority: job.priority,
                        resources: job.resources.clone(),
                        waiting: (job.life == Life::Queued).then(
                            || match queued_waiting_from_status(&job.status) {
                                Some(reason) => format!("排队：{reason}"),
                                None => self
                                    .waiting_reason(job)
                                    .map(|reason| format!("排队：{reason}"))
                                    .unwrap_or_else(|| "等待调度派发".into()),
                            },
                        ),
                        queue_order: self.queue_order(id),
                    },
                )
            })
            .collect();
        Some(TaskPublication {
            data: self.data.clone(),
            pool: self.task_pool(&person),
            person,
            out,
            jobs,
            active,
        })
    }

    pub(super) fn publish_tasks(&self) {
        for name in &self.task_subscribers {
            if let Some(snapshot) = self.task_publication(name) {
                queue_task_publication(snapshot);
            }
        }
    }

    pub(super) fn relay_plan(&mut self, job_id: &str, items: Vec<crate::protocol::Todo>) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (scope, asker, to) = (job.scope, job.asker.clone(), job.to.clone());
        let step = items
            .iter()
            .find(|item| item.status == crate::protocol::TodoStatus::InProgress)
            .map(|item| item.title.clone());
        let event = ServerMsg::Plan {
            job_id: job_id.into(),
            scope,
            asker: asker.clone(),
            runner: shown_runner(job),
            to: to.clone(),
            items,
        };
        if scope == Scope::Room {
            self.fanout(&event, None);
        } else {
            self.send_person(&asker, &event);
            if let Some(to) = to {
                self.send_person(&to, &event);
            }
        }
        if let Some(step) = step {
            self.update_status(job_id, step);
        }
    }

    fn pinned_runner_for_resume(&self, task: &crate::protocol::Task) -> String {
        if let Some(job) = self.jobs.get(&task.job_id) {
            return pinned_runner(job);
        }
        if let Some(job) = self.jobs.values().find(|job| {
            crate::jobs::task::owner(&self.data, &job.id).as_deref() == Some(task.id.as_str())
        }) {
            return pinned_runner(job);
        }
        pinned_runner_parts(
            &task.runner,
            &task.execution_device,
            crate::protocol::is_rumi(&task.runner),
        )
    }

    fn orphan_followup_rejection(&self, name: &str, runner: &str) -> Option<String> {
        let source = self.jobs.values().find(|job| {
            !job.chat
                && !job.foreground
                && matches!(job.life, Life::Queued | Life::Inflight)
                && job_host(job) == name
        })?;
        let source_agent = crate::protocol::device_agent_parts(&source.runner)
            .map(|(_, _, agent)| agent)
            .unwrap_or_else(|| source.runner.clone());
        let new_agent = crate::protocol::device_agent_parts(runner)
            .map(|(_, _, agent)| agent)
            .unwrap_or_else(|| runner.trim().to_string());
        if source_agent.eq_ignore_ascii_case(&new_agent) {
            Some("任务内续跑必须带父卡 id，已拒绝无父卡的同类任务".into())
        } else {
            None
        }
    }

    pub(super) fn start_independent(
        &mut self,
        name: &str,
        who: &str,
        text: String,
        runner: String,
        to: Option<String>,
        chat: bool,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        fallback_reason: Option<String>,
    ) {
        let text = text.trim().to_string();
        let runner = runner.trim();
        let resources = match super::scheduler::normalize_resources(resources) {
            Ok(resources) => resources,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return;
            }
        };
        let error = if text.is_empty() {
            Some("任务或对话不能为空")
        } else if to.as_ref().is_some_and(|to| to != runner || to == who) {
            Some("私信只能交给当前对方")
        } else if self.runner_host(runner).is_none()
            && (chat || self.resolve_runner(Some(runner)).is_err())
        {
            Some("执行者不在线")
        } else {
            None
        };
        if let Some(message) = error {
            self.send_to(
                name,
                &ServerMsg::Err {
                    message: message.into(),
                },
            );
            return;
        }
        let depends_on = match self.validate_dependencies(who, "", depends_on) {
            Ok(dependencies) => dependencies,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return;
            }
        };
        if !chat {
            if let Some(message) = self.orphan_followup_rejection(name, runner) {
                self.send_to(name, &ServerMsg::Err { message });
                return;
            }
        }
        let mut flags = AskFlags::task(None);
        flags.task = !chat;
        flags.managed = !chat;
        flags.chat = chat;
        flags.loop_on = !chat;
        flags.priority = priority;
        flags.resources = resources;
        flags.depends_on = depends_on;
        flags.edit = crate::protocol::is_rumi(runner) && self.editors.contains(who) && !chat;
        let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
        let line = ServerMsg::Msg {
            id: nid(),
            scope,
            from: who.into(),
            to: to.clone(),
            text: format!("@{runner} {text}"),
            ts: now_ms(),
        };
        if let ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } = &line
        {
            flags.submission_id = id.clone();
            let hist = Hist::Msg {
                id: id.clone(),
                scope: *scope,
                from: from.clone(),
                to: to.clone(),
                text: text.clone(),
                ts: *ts,
            };
            if *scope == Scope::Room {
                self.push_room(hist);
                self.fanout(&line, None);
            } else if let Some(peer) = to {
                self.push_dm(who, peer, hist);
                self.send_person(who, &line);
                self.send_person(peer, &line);
            }
        }
        if self.duplicate_submission(
            runner,
            scope,
            who,
            to.as_deref(),
            &text,
            &[],
            &flags.submission_id,
        ) {
            return;
        }
        let merge_runner = if runner.contains('/') {
            runner
        } else if flags.rumi || crate::protocol::is_rumi(runner) {
            RUMI
        } else {
            runner
        };
        if !chat
            && self.merge_similar_task(
                name,
                merge_runner,
                scope,
                who,
                to.as_deref(),
                &text,
                &flags.submission_id,
            )
        {
            return;
        }
        if let Some(job_id) = self.assign(runner, scope, who, to, text, flags) {
            if let Some(reason) = fallback_reason.as_deref() {
                self.note_fallback_reason(&job_id, reason);
            }
        }
    }

    fn merge_similar_task(
        &mut self,
        session: &str,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        submission_id: &str,
    ) -> bool {
        use crate::jobs::task::{self, RequirementUpdate, TaskStatus};

        let scope_name = if scope == Scope::Room { "room" } else { "dm" };
        let mut candidates: Vec<_> = task::list(&self.data)
            .into_iter()
            .filter(|record| {
                !record.deleted
                    && record.source.from == asker
                    && record.scope == scope_name
                    && record.runner == runner
                    && matches!(
                        record.status,
                        TaskStatus::Queued | TaskStatus::Running | TaskStatus::Paused
                    )
                    && (task::similar_request(&record.original_request, text)
                        || record
                            .requirement_updates
                            .iter()
                            .any(|update| task::similar_request(&update.text, text)))
            })
            .collect();
        if candidates.len() != 1 {
            return false;
        }

        let record = candidates.pop().unwrap();
        let previous = record.clone();
        let update = RequirementUpdate {
            source: submission_id.to_string(),
            round: record.requirement_updates.len().saturating_add(1) as u32,
            text: text.to_string(),
            acceptance: String::new(),
        };
        let merged = match task::merge_requirement(&self.data, &record.id, update) {
            Ok(record) => record,
            Err(message) => {
                self.send_to(session, &ServerMsg::Err { message });
                return true;
            }
        };

        let mut related: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                !job.foreground
                    && !job.chat
                    && job.review_of.is_empty()
                    && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
            })
            .cloned()
            .collect();
        related.sort_by_key(|job| job.seq);

        if let Some(job) = related.iter().rev().find(|job| job.life == Life::Queued) {
            let id = job.id.clone();
            let old_text = job.text.clone();
            let old_goal = job.goal.clone();
            let queued = self.jobs.get_mut(&id).unwrap();
            queued.text = merged.goal.clone();
            queued.goal = merged.goal.clone();
            if let Err(message) = self.save_queue() {
                let queued = self.jobs.get_mut(&id).unwrap();
                queued.text = old_text;
                queued.goal = old_goal;
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                self.send_to(session, &ServerMsg::Err { message });
                return true;
            }
            self.remember_job(&id, "queued", "");
        } else {
            let mut flags = AskFlags::task(None);
            if let Some(job) = related.iter().rev().find(|job| job.life == Life::Inflight) {
                flags.parent = job.id.clone();
                flags.iter = job.iter.saturating_add(1);
                flags.loop_on = job.loop_on;
                flags.loop_max = job.loop_max;
                flags.loop_total = job.loop_total;
                flags.watch = job.watch.clone();
                flags.relay_path = job.relay_path.clone();
                flags.edit = job.edit;
                flags.rumi = job.rumi;
            } else {
                flags.parent = record.id.clone();
            }
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(merged.goal.clone());
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.submission_id = submission_id.to_string();
            let followup = format!(
                "同一任务新增要求：\n{text}\n\n完整任务目标：\n{}",
                merged.goal
            );
            if self
                .assign(
                    runner,
                    scope,
                    asker,
                    to.map(str::to_string),
                    followup,
                    flags,
                )
                .is_none()
            {
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                return true;
            }
        }

        let notice = format!("已并入 {}", record.id);
        let ts = now_ms();
        if scope == Scope::Room {
            self.note(&notice);
        } else if let Some(peer) = to {
            self.push_dm(
                asker,
                peer,
                Hist::Sys {
                    text: notice.clone(),
                    ts,
                },
            );
            let message = ServerMsg::Sys { text: notice, ts };
            self.send_person(asker, &message);
            self.send_person(peer, &message);
        }
        self.publish_tasks();
        true
    }

    pub(super) fn answer_task(
        &mut self,
        who: &str,
        answer: &crate::protocol::TaskAnswer,
    ) -> Result<(), crate::protocol::TaskAnswerError> {
        use crate::jobs::{control, task};
        let mut record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        if let Some(binding) = crate::prefs::candidate_binding(&record) {
            if binding.person != who {
                return Err("只能由偏好提出人确认".into());
            }
            if control::check_answer(&record, who, answer)? {
                self.publish_tasks();
                return Ok(());
            }
            record.confirmation.as_mut().unwrap().answer = Some(answer.clone());
            task::archive_confirmation(&mut record);
            match answer.choice.as_deref() {
                Some("confirm") => {
                    crate::prefs::activate_candidate(&self.data, who, &binding.entry_id)
                        .map_err(crate::protocol::TaskAnswerError::from)?;
                    record.status = task::TaskStatus::Done;
                    record.result = "偏好已生效；旧生效偏好已标为已取代（历史保留）。".into();
                }
                Some("ignore") => {
                    record.status = task::TaskStatus::Done;
                    record.result = "偏好候选已忽略，未生效。".into();
                }
                _ => return Err("回答须选择有效选项或填写允许的文本（最多16000字节）".into()),
            }
            record.updated_ms = now_ms();
            task::save(&self.data, &record).map_err(|error| {
                crate::protocol::TaskAnswerError::from(format!("偏好确认保存失败：{error}"))
            })?;
            task::append_log(
                &self.data,
                &record.id,
                "confirmation:answer",
                None,
                "",
                &answer.submission_id,
            );
            self.publish_tasks();
            return Ok(());
        }
        if control::check_answer(&record, who, answer)? {
            self.schedule();
            self.publish_tasks();
            return Ok(());
        }
        if record
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.question.title == "离线排队超时")
            && answer.choice.as_deref() == Some("cancel")
        {
            let parent = record.confirmation.as_ref().unwrap().question.id.clone();
            self.cancel_job(who, &parent)
                .map_err(crate::protocol::TaskAnswerError::from)?;
            record = task::load(&self.data, &record.id).ok_or("任务不存在")?;
            record.confirmation.as_mut().unwrap().answer = Some(answer.clone());
            task::archive_confirmation(&mut record);
            task::save(&self.data, &record)
                .map_err(|error| crate::protocol::TaskAnswerError::from(error.to_string()))?;
            self.publish_tasks();
            return Ok(());
        }
        self.retire_pending_reviews();
        let confirmation = record.confirmation.as_ref().unwrap();
        if self.jobs.values().any(|job| {
            !job.foreground
                && !job.chat
                && job.review_of.is_empty()
                && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
        }) {
            return Err("原任务仍在执行或排队，不能回答".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let parent = &confirmation.question.id;
        let source = rows
            .iter()
            .find(|row| &row.id == parent)
            .ok_or("任务链不完整")?;
        let progress = record.iteration.unwrap_or(crate::protocol::TaskIteration {
            current: source.iter.max(1),
            ..Default::default()
        });
        let option = answer.choice.as_ref().and_then(|id| {
            confirmation
                .question
                .options
                .iter()
                .find(|option| &option.id == id)
        });
        let mut text =
            control::resume_prompt(&record.id, &record.goal, &record.result, Some(&record));
        text.push_str(&format!(
            "\n\n原任务确认回答（task_id={}，question_id={}，version={}，submission_id={}）：\n问题：{}\n",
            record.id, answer.question_id, answer.version, answer.submission_id, confirmation.question.prompt,
        ));
        if let Some(option) = option {
            text.push_str(&format!("选择：{} — {}\n", option.id, option.label));
            if !option.cost.is_empty() {
                text.push_str(&format!("已确认代价：{}\n", option.cost));
            }
        }
        if !answer.text.trim().is_empty() {
            text.push_str(&format!("输入：{}\n", answer.text));
        }
        text.push_str(&format!(
            "原验收标准不变：{}\n仅按本次明确回答的范围续接；回答已接收不代表任务完成。",
            record.acceptance.join("；"),
        ));
        let reroute = confirmation.question.title != "离线排队超时"
            && rows
                .iter()
                .find(|row| row.id == record.id)
                .is_some_and(|root| source.from != root.from);
        let runner = if reroute {
            text.push_str(
                "\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；不要从头重跑。",
            );
            RUMI.to_string()
        } else {
            source.runner.clone()
        };
        control::answer(
            &self.data,
            who,
            answer,
            task::PendingContinuation {
                parent: parent.clone(),
                runner: runner.clone(),
                text,
                iter: progress.current.saturating_add(1),
                loop_on: true,
                loop_max: progress.budget,
                loop_total: progress.total,
                edit: crate::protocol::is_rumi(&runner) && self.editors.contains(who),
                rumi: crate::protocol::is_rumi(&runner),
                submission_id: answer.submission_id.clone(),
                to: (record.scope == "dm").then(|| record.runner.clone()),
                ..Default::default()
            },
        )?;
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    fn fulfill_confirmation_from_result(&mut self, job: &Job, full: &str) -> Result<bool, String> {
        use crate::jobs::control::SYSTEM_FULFILL_PREFIX;
        let Some(link) = crate::agent::job_loop::answers_confirmation(full)? else {
            return Ok(false);
        };
        // 兑现方自身须先过验收：标记里的 acceptance_result 套到兑现任务记录上校验并落盘。
        let results = crate::agent::job_loop::acceptance_results(full)?;
        if let Some(mut completed) = self.task_record_for_gate(job) {
            if let Some(results) = &results {
                completed.acceptance_result = results.clone();
            }
            if let Some(error) = crate::jobs::task::completion_error(&completed) {
                return Err(format!("兑现任务未通过验收，不能兑现原确认：{error}"));
            }
        }
        if let Some(results) = results {
            let meta = crate::protocol::PlanMeta {
                acceptance_result: Some(results),
                ..Default::default()
            };
            crate::jobs::task::validate_plan_results(&self.data, &job.id, None, Some(&meta))?;
            crate::jobs::task::on_plan_update(
                &self.data,
                &job.id,
                &shown_runner(job),
                None,
                Some(&meta),
            )
            .ok_or("兑现任务的验收回报保存失败")?;
        }
        let answer = crate::protocol::TaskAnswer {
            task_id: link.task_id,
            question_id: link.question_id,
            version: link.version,
            submission_id: format!("{SYSTEM_FULFILL_PREFIX}{}", job.id),
            choice: link.choice,
            text: link.text,
        };
        crate::jobs::control::fulfill_confirmation(&self.data, &answer, &job.id, &link.evidence)
            .map_err(|error| error.message)
    }

    pub(super) fn withdraw_task_answer(
        &mut self,
        who: &str,
        answer: &crate::protocol::TaskAnswer,
    ) -> Result<(), String> {
        use crate::jobs::task;
        let mut record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        if record.source.from != who {
            return Err("只能由原任务提出人撤回".into());
        }
        if record.deleted || record.status == task::TaskStatus::Cancelled {
            return Err("任务已删除或停止，不能撤回".into());
        }
        let confirmation = record.confirmation.as_ref().ok_or("该问题已处理")?;
        if confirmation.question.id != answer.question_id
            || confirmation.question.version != answer.version
        {
            return Err("问题已更新，不能撤回旧回复".into());
        }
        if confirmation.answer.as_ref() != Some(answer) {
            return Err("回复绑定不匹配，不能撤回".into());
        }
        if confirmation.withdrawn {
            return Ok(());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let matching: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.submission_id == answer.submission_id)
            .collect();
        if matching.iter().any(|job| job.life != Life::Queued)
            || rows
                .iter()
                .any(|row| row.submission_id == answer.submission_id && row.phase != "queued")
            || (matching.is_empty()
                && !record
                    .pending
                    .iter()
                    .any(|pending| pending.submission_id == answer.submission_id))
        {
            return Err("任务已执行，不能撤回".into());
        }
        let queued: Vec<_> = matching.iter().map(|job| job.id.clone()).collect();
        record.confirmation.as_mut().unwrap().withdrawn = true;
        for confirmation in record
            .steps
            .iter_mut()
            .flat_map(|step| &mut step.confirmations)
        {
            if confirmation.answer.as_ref() == Some(answer) {
                confirmation.withdrawn = true;
            }
        }
        record
            .pending
            .retain(|pending| pending.submission_id != answer.submission_id);
        record.status = if record.pending.is_empty() {
            task::TaskStatus::Paused
        } else {
            task::TaskStatus::Queued
        };
        record.result = "回复已撤回，旧链接已失效".into();
        record.updated_ms = now_ms();
        task::save(&self.data, &record).map_err(|error| {
            let message = format!("撤回保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })?;
        // The persisted withdrawal also guards dispatch if queue cleanup fails.
        for id in queued {
            self.jobs.remove(&id);
        }
        if let Err(message) = self.save_queue() {
            self.review_error(who, &format!("撤回已保存，队列清理失败：{message}"));
        }
        task::append_log(
            &self.data,
            &record.id,
            "confirmation:withdraw",
            None,
            "",
            &answer.submission_id,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn cancel_job(&mut self, who: &str, id: &str) -> Result<(), String> {
        let row = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: Some(id.into()),
                limit: 1,
            },
        )
        .into_iter()
        .next()
        .ok_or("job 不存在；请指定完整 job id")?;
        if !crate::jobs::control::same_requester_identity(&row.from, who) {
            return Err("只能由 job 发起人取消".into());
        }
        if row.result == STOPPED {
            return Ok(());
        }
        if !self.jobs.contains_key(id)
            && !matches!(row.phase.as_str(), "queued" | "blocked" | "paused")
        {
            return Err("job 已结束，不能取消".into());
        }
        let owner = crate::jobs::task::owner(&self.data, id);
        let only_job = owner.as_ref().is_some_and(|owner| {
            !self.jobs.values().any(|job| {
                job.id != id
                    && crate::jobs::task::owner(&self.data, &job.id).as_ref() == Some(owner)
            })
        });
        let queued = self
            .jobs
            .get(id)
            .filter(|job| job.life == Life::Queued)
            .cloned();
        if queued.is_some() {
            self.jobs.remove(id);
            if let Err(error) = self.save_queue() {
                self.jobs.insert(id.into(), queued.unwrap());
                return Err(error);
            }
        }
        if only_job {
            if let Err(error) = crate::jobs::control::record(
                &self.data,
                owner.as_deref().unwrap(),
                crate::protocol::TaskAction::Stop,
                who,
                id,
            ) {
                if let Some(job) = queued {
                    self.jobs.insert(id.into(), job);
                    self.save_queue()?;
                }
                return Err(error);
            }
        }
        if let Some(job) = self.jobs.get_mut(id) {
            job.isolated_stop = true;
            let host = job_host(job).to_string();
            self.send_to(&host, &ServerMsg::Cancel { job_id: id.into() });
        } else if let Some(mut job) = queued {
            job.isolated_stop = true;
            self.emit_terminal(&job, Phase::Error, STOPPED.into());
        } else {
            crate::jobs::persist_meta(
                &self.data,
                id,
                &row.from,
                &row.runner,
                "error",
                &row.task,
                STOPPED,
                now_ms(),
                &row.parent,
                row.iter,
                &row.kind,
                &row.scope,
                &row.submission_id,
            );
        }
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn control_task(
        &mut self,
        who: &str,
        id: &str,
        action: crate::protocol::TaskAction,
    ) -> Result<(), String> {
        use crate::protocol::TaskAction;
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = crate::jobs::task::view(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| {
                task.id == id || task.job_id == id || task.jobs.iter().any(|job| job == id)
            })
            .cloned()
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let held = live.as_ref().is_some_and(|id| self.jobs[id].held);
        if held && action == TaskAction::Delete {
            return Err("任务仍有暂停的待执行项，请先停止该任务再删除".into());
        }
        let alive = live.is_some() && !held;
        if let Some(id) = live {
            task.job_id = id;
            task.status = if held {
                "paused"
            } else if self.jobs[&task.job_id].life == Life::Inflight {
                "inflight"
            } else {
                "queued"
            }
            .into();
        }
        // 与 tasks 页一致：hub 里已没有的排队/执行任务按 paused 算（可删除）。
        let mut shown = task.clone();
        crate::jobs::task::pause_orphan(&mut shown, alive);
        let status = if action == TaskAction::Delete {
            &shown.status
        } else {
            &task.status
        };
        crate::jobs::control::check(action, status, alive)?;
        let rec = crate::jobs::task::load(&self.data, &task.id);
        match action {
            TaskAction::Delete => {
                // 链上记 cleared（task_list / view / pending_tasks 都认），记录标 deleted；落盘后重启也不回来。
                let ts = now_ms();
                let mut ids = vec![task.job_id.clone()];
                if task.id != task.job_id {
                    ids.push(task.id.clone());
                }
                for job_id in &ids {
                    crate::jobs::persist_meta(
                        &self.data, job_id, "", "", "cleared", "", "", ts, "", 0, "", "", "",
                    );
                }
                if rec.is_none() {
                    crate::jobs::task::save(
                        &self.data,
                        &crate::jobs::task::TaskRecord {
                            id: task.id.clone(),
                            title: task.title.clone(),
                            runner: task.runner.clone(),
                            created_ms: ts,
                            ..Default::default()
                        },
                    )
                    .map_err(|error| format!("删除记录保存失败：{error}"))?;
                }
                crate::jobs::control::record(&self.data, &task.id, action, who, &task.job_id)?;
                self.publish_tasks();
            }
            TaskAction::Stop | TaskAction::Pause => {
                let queued: Vec<_> = self
                    .jobs
                    .values()
                    .filter(|job| {
                        job.life == Life::Queued
                            && (job.id == task.job_id
                                || crate::jobs::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id))
                    })
                    .cloned()
                    .collect();
                for job in &queued {
                    if action == TaskAction::Pause && job.id != task.job_id {
                        self.jobs.get_mut(&job.id).unwrap().held = true;
                    } else {
                        self.jobs.remove(&job.id);
                    }
                }
                let persist = self.save_queue().and_then(|()| {
                    crate::jobs::control::record(&self.data, &task.id, action, who, &task.job_id)
                });
                if let Err(error) = persist {
                    for job in queued {
                        self.jobs.insert(job.id.clone(), job);
                    }
                    self.save_queue()?;
                    return Err(error);
                }
                for job in &queued {
                    if !self.jobs.contains_key(&job.id) {
                        self.emit_terminal(job, Phase::Error, STOPPED.into());
                    }
                }
                if let Some(job) = self.jobs.get_mut(&task.job_id) {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_to(&host, &ServerMsg::Cancel { job_id });
                } else {
                    self.promote(&task.runner);
                }
                self.publish_tasks();
            }
            TaskAction::Resume | TaskAction::Start => {
                if held {
                    let ids: Vec<_> = self
                        .jobs
                        .values()
                        .filter(|job| {
                            job.held
                                && crate::jobs::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id)
                        })
                        .map(|job| job.id.clone())
                        .collect();
                    for id in &ids {
                        self.jobs.get_mut(id).unwrap().held = false;
                    }
                    let persist = self.save_queue().and_then(|()| {
                        crate::jobs::control::record(
                            &self.data,
                            &task.id,
                            action,
                            who,
                            &task.job_id,
                        )
                    });
                    if let Err(error) = persist {
                        for id in &ids {
                            self.jobs.get_mut(id).unwrap().held = true;
                        }
                        self.save_queue()?;
                        return Err(error);
                    }
                    self.schedule();
                    self.publish_tasks();
                    return Ok(());
                }
                let origin = crate::jobs::root(&rows, &task.job_id).ok_or("任务链不完整")?;
                let reroute = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .is_some_and(|row| !row.from.is_empty() && row.from != origin.from);
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = task.job_id.clone();
                flags.iter = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .map_or(1, |row| row.iter.saturating_add(1));
                let goal = rec
                    .as_ref()
                    .map_or(origin.task.as_str(), |record| record.goal.as_str());
                flags.goal = Some(goal.to_string());
                if let Some(record) = &rec {
                    flags.priority = record.priority;
                    flags.resources = record.resources.clone();
                    flags.depends_on = record.depends_on.clone();
                }
                flags.edit = crate::protocol::is_rumi(&task.runner) && self.editors.contains(who);
                let text =
                    crate::jobs::control::resume_prompt(&task.id, goal, &task.result, rec.as_ref());
                let mut text = text;
                let runner = if reroute {
                    text.push_str(
                        "\n\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；按上面的续跑信息接着做，不要从头重跑。",
                    );
                    RUMI.to_string()
                } else {
                    self.pinned_runner_for_resume(&task)
                };
                let (scope, peer, job_id) = (task.scope, task.peer.clone(), task.job_id.clone());
                let id = task.id.clone();
                if self
                    .assign(&runner, scope, who, peer, text, flags)
                    .is_none()
                {
                    return Err("执行者不在线，任务未恢复".into());
                }
                crate::jobs::control::record(&self.data, &id, action, who, &job_id)?;
            }
        }
        Ok(())
    }

    pub(super) fn resume_context(
        &self,
        asker: &str,
        runner: &str,
        text: String,
        flags: &mut AskFlags,
    ) -> String {
        if flags.images.is_empty() && self.is_progress_query(asker, Scope::Room, &text) {
            return text;
        }
        let pending: Vec<_> = crate::jobs::pending_tasks(&self.data, Some(asker))
            .into_iter()
            .filter(|row| {
                row.runner == runner
                    && text
                        .split(|c: char| {
                            !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.')
                        })
                        .any(|word| word == row.id)
            })
            .collect();
        let [pending] = pending.as_slice() else {
            return text;
        };
        if self
            .jobs
            .values()
            .any(|job| job.id == pending.id || job.parent == pending.id)
        {
            return text;
        }
        flags.parent = pending.id.clone();
        flags.task = true;
        flags.managed = pending.kind == "managed_task";
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(origin) = crate::jobs::root(&rows, &pending.id) {
            flags.goal = Some(format!(
                "{}\n\n来自 {asker} 的条件更新（不替代原验收标准）：\n{text}",
                origin.task,
            ));
        }
        crate::agent::job_loop::resume_task(&pending, &text)
    }

    pub(super) fn link_task(&self, job: &mut Job, id: &str) -> Result<(), String> {
        if job.scope != Scope::Room {
            return Err("私信不能关联房间任务".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let owner = crate::jobs::root(&rows, &job.id).ok_or("当前任务链无法读取")?;
        let target = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("关联任务不存在")?;
        let origin = crate::jobs::root(&rows, id).ok_or("关联任务链无效")?;
        if !job.foreground
            && owner.id != origin.id
            && matches!(owner.kind.as_str(), "task" | "managed_task" | "review")
        {
            return Err("续派 task_id 不属于当前任务链".into());
        }
        if target.scope != "room"
            || origin.from != owner.from
            || !matches!(target.kind.as_str(), "task" | "review" | "managed_task")
            || matches!(target.phase.as_str(), "cleared")
            || matches!(target.result.as_str(), STOPPED | "断线取消")
        {
            return Err("不能关联其他提出人、私信或已清空/停止的任务".into());
        }
        let mut cursor = target;
        loop {
            if cursor.phase == "cleared" {
                return Err("不能关联已清空的任务链".into());
            }
            if cursor.id == job.id {
                return Err("任务关联不能形成环".into());
            }
            if cursor.parent.is_empty() {
                break;
            }
            cursor = rows
                .iter()
                .find(|row| row.id == cursor.parent)
                .ok_or("关联任务链无效")?;
        }
        job.parent = id.to_string();
        job.task = true;
        job.managed |= origin.kind == "managed_task" || target.kind == "managed_task";
        if owner.id != origin.id {
            job.goal = format!(
                "{}\n\n本次请求（不替代原验收标准）：\n{}",
                origin.task, job.goal,
            );
        }
        Ok(())
    }

    pub(super) fn queue_review(&mut self, job: &Job, phase: Phase, result: &str) {
        if self.review_has_pending_gate(&job.id) {
            self.retire_pending_reviews();
            return;
        }
        if let Some(reason) = crate::agent::job_loop::guard_reason(result) {
            self.record_guard(job, &reason);
            return;
        }
        if job.scope != Scope::Room || job.rumi || !job.task || self.reviews.contains_key(&job.id) {
            return;
        }
        let review_id = self
            .jobs
            .values()
            .find(|review| review.review_of == job.id)
            .map(|review| review.id.clone())
            .unwrap_or_default();
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let Some(origin) = crate::jobs::root(&rows, &job.id) else {
            self.review_error(&job.asker, "找不到原任务，结果未自动回传");
            return;
        };
        let asker = origin.from.clone();
        self.reviews.insert(
            job.id.clone(),
            ReviewEvent {
                asker: asker.clone(),
                runner: shown_runner(job),
                goal: job.goal.clone(),
                result: result.to_string(),
                phase: crate::jobs::phase_name(phase).into(),
                review_id,
            },
        );
        if let Err(error) = self.try_save() {
            self.review_error(&asker, &format!("回传事件保存失败：{error}"));
            return;
        }
        self.deliver_reviews();
    }

    pub(super) fn review_error(&mut self, asker: &str, message: &str) {
        crate::log_err(&self.data, message);
        self.send_person(
            asker,
            &ServerMsg::Err {
                message: message.to_string(),
            },
        );
    }

    pub(super) fn ack_review(&mut self, job: &Job) {
        if !self
            .reviews
            .get(&job.review_of)
            .is_some_and(|event| event.review_id == job.id)
        {
            return;
        }
        let event = self.reviews.remove(&job.review_of).unwrap();
        if let Err(error) = self.try_save() {
            let asker = event.asker.clone();
            self.reviews.insert(job.review_of.clone(), event);
            self.review_error(&asker, &format!("回传确认保存失败：{error}"));
        }
    }

    fn review_has_pending_gate(&self, source: &str) -> bool {
        crate::jobs::task::owner(&self.data, source)
            .is_some_and(|id| self.task_has_pending_gate(&id))
    }

    pub(super) fn retire_pending_reviews(&mut self) -> bool {
        let queued: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && !job.review_of.is_empty()
                    && self.review_has_pending_gate(&job.review_of)
            })
            .map(|job| job.id.clone())
            .collect();
        let removed: Vec<_> = queued
            .into_iter()
            .filter_map(|id| self.jobs.remove(&id))
            .collect();
        if !removed.is_empty() {
            if let Err(message) = self.save_queue() {
                let asker = removed[0].asker.clone();
                for job in removed {
                    self.jobs.insert(job.id.clone(), job);
                }
                self.review_error(&asker, &message);
                return false;
            }
        }
        let mut changed = !removed.is_empty();
        for job in removed {
            self.archive(&job, "blocked", "原任务待决问题未回答，自动收回评审");
        }
        let sources: Vec<_> = self
            .reviews
            .keys()
            .filter(|source| self.review_has_pending_gate(source))
            .cloned()
            .collect();
        for source in sources {
            let event = self.reviews.remove(&source).unwrap();
            if let Err(error) = self.try_save() {
                self.reviews.insert(source, event.clone());
                self.review_error(&event.asker, &format!("待决评审清理失败：{error}"));
            } else {
                changed = true;
            }
        }
        changed
    }

    pub(super) fn deliver_reviews(&mut self) {
        self.retire_pending_reviews();
        if self.reviews.is_empty() || self.runner_host(RUMI).is_none() {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for (source, event) in self.reviews.clone() {
            if let Some(reason) = crate::agent::job_loop::guard_reason(&event.result) {
                self.record_guard_notice(&source, &event.runner, &reason);
                self.reviews.remove(&source);
                if let Err(error) = self.try_save() {
                    let asker = event.asker.clone();
                    self.reviews.insert(source, event);
                    self.review_error(&asker, &format!("守卫回传事件清理失败：{error}"));
                }
                continue;
            }
            if self.review_has_pending_gate(&source) {
                continue;
            }
            if let Some(review_id) = self
                .jobs
                .values()
                .find(|job| job.review_of == source)
                .map(|job| job.id.clone())
            {
                if event.review_id != review_id {
                    self.reviews.get_mut(&source).unwrap().review_id = review_id;
                    if let Err(error) = self.try_save() {
                        self.reviews.get_mut(&source).unwrap().review_id = event.review_id.clone();
                        self.review_error(&event.asker, &format!("回传关联保存失败：{error}"));
                    }
                }
                continue;
            }
            if self.jobs.contains_key(&event.review_id) {
                continue;
            }
            if rows.iter().any(|row| {
                row.id == event.review_id
                    && (matches!(row.phase.as_str(), "accepted" | "blocked" | "cleared")
                        || (row.phase == "handoff"
                            && rows.iter().any(|child| child.parent == row.id))
                        || row.result == STOPPED)
            }) {
                self.reviews.remove(&source);
                self.save();
                continue;
            }
            if !event.review_id.is_empty() {
                crate::jobs::persist_meta(
                    &self.data,
                    &event.review_id,
                    "",
                    "",
                    "error",
                    "",
                    "断线取消",
                    now_ms(),
                    "",
                    0,
                    "",
                    "",
                    "",
                );
            }
            let text = serde_json::json!({
                "event": "task_result", "source_id": source, "from": event.runner,
                "asker": event.asker,
                "runner": event.runner, "goal": event.goal, "status": event.phase,
                "result": event.result,
            })
            .to_string();
            let mut flags = AskFlags::task(None);
            flags.parent = source.clone();
            flags.task = true;
            flags.managed = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: Some(source.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.edit = self.editors.contains(&event.asker);
            flags.review_of = source;
            flags.goal = Some(event.goal);
            self.assign(RUMI, Scope::Room, &event.asker, None, text, flags);
        }
    }

    pub(super) fn note(&mut self, text: &str) {
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.to_string(),
            ts,
        });
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts,
            },
            None,
        );
    }

    pub(super) fn record_guard(&mut self, job: &Job, reason: &str) {
        self.record_guard_notice(&job.id, &shown_runner(job), reason);
    }

    fn record_guard_notice(&mut self, source: &str, runner: &str, reason: &str) {
        let id = crate::jobs::task::owner(&self.data, source).unwrap_or_else(|| source.to_string());
        if crate::jobs::task::read_log(&self.data, &id)
            .iter()
            .any(|line| {
                line["event"] == "guard" && line["job_id"] == source && line["note"] == reason
            })
        {
            return;
        }
        crate::jobs::task::append_log(&self.data, &id, "guard", None, source, reason);
        self.note(&format!("{runner}：{reason}"));
    }

    pub(super) fn assign(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        mut flags: AskFlags,
    ) -> Option<String> {
        if flags.review_of.is_empty()
            && flags.images.is_empty()
            && self.is_progress_query(asker, scope, &text)
        {
            flags.task = false;
            flags.managed = false;
            flags.loop_on = false;
            flags.edit = false;
            flags.foreground = true;
            flags.parent.clear();
            flags.goal = None;
            flags.continue_of = None;
        }
        let runner = if runner.contains('/') {
            flags.rumi = self.qualified_rumi(runner) || crate::protocol::is_rumi(runner);
            runner.trim()
        } else if flags.rumi || crate::protocol::is_rumi(runner) {
            flags.rumi = true;
            RUMI
        } else {
            runner.trim()
        };
        let host = match self.runner_host(runner) {
            Some(host) => host,
            None if crate::protocol::device_agent_parts(runner)
                .is_some_and(|(owner, _, _)| owner == "*")
                && self.resolve_runner(Some(runner)).is_ok() =>
            {
                String::new()
            }
            None => {
                self.review_error(
                    asker,
                    &format!("无法解析执行 agent 或机器：{runner}；任务未入队"),
                );
                return None;
            }
        };
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let continue_parent = flags.continue_of.clone();
        let continue_watch = flags.watch.clone();
        let review_of = flags.review_of.clone();
        self.jobs.insert(
            job_id.clone(),
            Job {
                id: job_id.clone(),
                scope,
                asker: asker.to_string(),
                runner: runner.to_string(),
                host,
                execution_device: String::new(),
                to,
                goal: flags.goal.unwrap_or_else(|| text.clone()),
                text,
                sent_text: String::new(),
                images: flags.images,
                answer: String::new(),
                status: String::new(),
                execution: crate::protocol::ExecutionState::Running,
                life: Life::Queued,
                seq,
                edit: flags.edit,
                rumi: flags.rumi,
                watch: flags.watch,
                relay_path: flags.relay_path,
                loop_on: flags.loop_on,
                loop_max: crate::agent::job_loop::clamp_max(flags.loop_max),
                loop_total: flags.loop_total,
                parent: flags.parent,
                iter: flags.iter.max(1),
                task: flags.task,
                review_of: flags.review_of,
                chat: flags.chat,
                isolated_stop: false,
                managed: flags.managed,
                submission_id: flags.submission_id,
                accepted_ms: now_ms(),
                offline_since_ms: None,
                heartbeat_ms: 0,
                foreground: flags.foreground,
                priority: flags.priority,
                resources: flags.resources,
                depends_on: flags.depends_on,
                held: false,
                aide_wait: flags.aide_wait,
            },
        );
        if let Err(message) = self.save_queue() {
            self.jobs.remove(&job_id);
            self.send_person(asker, &ServerMsg::Err { message });
            return None;
        }
        if let Some(event) = self.reviews.get_mut(&review_of) {
            let previous = event.review_id.clone();
            event.review_id = job_id.clone();
            if let Err(error) = self.try_save() {
                self.jobs.remove(&job_id);
                if let Err(message) = self.save_queue() {
                    self.review_error(asker, &message);
                }
                self.reviews.get_mut(&review_of).unwrap().review_id = previous;
                self.review_error(asker, &format!("回传投递保存失败：{error}"));
                return None;
            }
        }
        self.remember_job(&job_id, "queued", "");
        let runner = shown_runner(self.jobs.get(&job_id).unwrap());
        self.update_status(&job_id, format!("{runner} 正在处理（排队中）"));
        if let Some(parent) = continue_parent {
            if let Some(watch) = continue_watch {
                let (scope, asker, runner_name, to) = {
                    let job = self.jobs.get(&job_id).unwrap();
                    (
                        job.scope,
                        job.asker.clone(),
                        shown_runner(job),
                        job.to.clone(),
                    )
                };
                self.send_to(
                    &watch,
                    &ServerMsg::Prog {
                        job_id: parent,
                        scope,
                        asker,
                        runner: runner_name,
                        to,
                        phase: Phase::Continue,
                        text: job_id.clone(),
                        ts: now_ms(),
                    },
                );
            }
        }
        self.schedule();
        Some(job_id)
    }

    pub(super) fn launch(&mut self, id: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let queued = job.life == Life::Queued;
        if queued && !self.eligible(job) {
            return;
        }
        let asker = job.asker.clone();
        let (host, request) = match self.job_request(id) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(message) => {
                crate::log_err(&self.data, &message);
                self.send_person(
                    &asker,
                    &ServerMsg::Err {
                        message: message.clone(),
                    },
                );
                if let Some(job) = self.jobs.remove(id) {
                    self.settle(
                        job,
                        Phase::Error,
                        format!("{}{message}", crate::agent::copilot::STARTUP_FAILED),
                    );
                }
                return;
            }
        };
        if let Some(job) = self.jobs.get(id) {
            match self.prepare_main_repo_guard(job) {
                Ok(Some(guard)) => {
                    self.main_repo_guards.insert(id.to_string(), guard);
                }
                Ok(None) => {}
                Err(message) => {
                    let Some(job) = self.jobs.remove(id) else {
                        return;
                    };
                    self.main_repo_guards.remove(id);
                    self.settle(job, Phase::Error, message);
                    return;
                }
            }
        }
        let job = self.jobs.get_mut(id).unwrap();
        job.life = Life::Inflight;
        job.host = host.clone();
        job.execution_device = self
            .seats
            .get(&host)
            .map(|seat| seat.device.clone())
            .unwrap_or_default();
        if queued {
            if let Err(message) = self.save_queue() {
                let job = self.jobs.get_mut(id).unwrap();
                job.life = Life::Queued;
                job.execution_device.clear();
                self.send_person(&asker, &ServerMsg::Err { message });
                return;
            }
            self.remember_job(id, "inflight", "");
        }
        if let ServerMsg::Job { text, .. } = &request {
            self.update_status(
                id,
                format!(
                    "{} 正在处理（准备处理 {}；等待接通）",
                    shown_runner(self.jobs.get(id).unwrap()),
                    crate::agent::copilot::one_line(text),
                ),
            );
        }
        self.send_to(&host, &request);
    }

    fn job_request(&self, id: &str) -> Result<Option<(String, ServerMsg)>, String> {
        let Some(job) = self.jobs.get(id) else {
            return Ok(None);
        };
        let Some(host) = self.runner_host_for_job(job) else {
            return Ok(None);
        };
        let runner = job.runner.clone();
        let voice = if let Some(voice) = self.qualified_voice(&runner) {
            voice
        } else if job.chat {
            shown_runner(job)
        } else if host == runner || job.rumi {
            String::new()
        } else {
            runner.clone()
        };
        let scope = job.scope;
        let asker = job.asker.clone();
        let to = job.to.clone();
        let mut text = job.text.clone();
        let mcp_config = self.mcp_configs.get(&asker).cloned();
        if let Some(hint) = super::link_mcp::executor_hint_sentence(&self.data, &text) {
            text.push_str("\n\n");
            text.push_str(&hint);
        }
        let images = job.images.clone();
        let edit = job.edit;
        let rumi = job.rumi;
        let review = !job.review_of.is_empty();
        let chat = job.chat;
        let task = job.managed || job.submission_id.starts_with("manual-continue:");
        let foreground = job.foreground;
        let progress_query = self.is_progress_job(job);
        if !chat {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let task_id = crate::jobs::root(&rows, id).map(|row| row.id.as_str());
            let cwd = self
                .mounts
                .get(if voice.is_empty() { &runner } else { &voice })
                .filter(|m| !m.cwd.is_empty())
                .map(|m| Path::new(&m.cwd));
            text = crate::evidence::Store::new(&self.data)
                .inject_for(cwd, &shown_runner(job), task_id, text.clone())
                .map_err(|error| format!("任务 {id} 证据索引读取失败：{error}"))?;
        }
        let mut transcript = self.transcript(scope, &asker, &runner);
        if !chat && !foreground && !progress_query {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let owner = crate::jobs::root(&rows, id)
                .map(|row| row.from.as_str())
                .unwrap_or(&asker);
            let preferences =
                crate::prefs::select(&self.data, owner, &format!("{}\n{}", job.goal, job.text))
                    .map_err(|error| format!("任务 {id} 偏好读取失败：{error}"))?;
            transcript.push(Line {
                from: crate::prefs::INJECTION_FROM.into(),
                text: serde_json::to_string(&preferences)
                    .map_err(|error| format!("任务 {id} 偏好序列化失败：{error}"))?,
            });
        }
        if scope == Scope::Room {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let owner = crate::jobs::root(&rows, id)
                .map(|row| row.from.as_str())
                .unwrap_or(&asker);
            let agents: Vec<_> = self
                .backend_rows()
                .into_iter()
                .map(|backend| {
                    let duty = if backend.name == RUMI {
                        None
                    } else {
                        crate::agent::backends::duty(&self.data, &backend.name)
                            .map(|body| crate::agent::prompt::clip_head(&body, 600))
                    };
                    serde_json::json!({"name": backend.name, "state": backend.state, "duty": duty})
                })
                .collect();
            let mut tasks = crate::jobs::room_tasks(&rows, owner, Some(&job.parent));
            tasks.retain(|task| task["id"] != id);
            transcript.push(Line {
                from: crate::agent::prompt::TASK_FROM.into(),
                text: serde_json::json!({
                    "request_id": id, "from": owner,
                    "related_task": job.parent, "goal": job.goal,
                    "tasks": tasks, "agents": agents,
                })
                .to_string(),
            });
        }
        if !chat && !foreground {
            let state = crate::jobs::task::owner(&self.data, id)
                .and_then(|task_id| crate::jobs::task::load(&self.data, &task_id))
                .or_else(|| crate::jobs::task::load(&self.data, id))
                .map(|rec| crate::jobs::context::task_state(&rec));
            if let Some(state) = state {
                transcript.push(Line {
                    from: crate::jobs::context::STATE_FROM.into(),
                    text: state,
                });
            }
        }
        let prior = if rumi && !review && !task && !chat && !progress_query {
            self.peer_progress(id, &runner)
        } else {
            String::new()
        };
        let duty = if rumi {
            crate::agent::backends::duty(&self.data, RUMI).unwrap_or_default()
        } else if voice.is_empty() {
            String::new()
        } else {
            crate::agent::backends::duty(&self.data, &voice).unwrap_or_default()
        };
        Ok(Some((
            host,
            ServerMsg::Job {
                job_id: id.to_string(),
                scope,
                asker,
                to,
                text,
                mcp_config,
                images,
                transcript,
                edit,
                rumi,
                review,
                voice,
                prior,
                duty,
                chat,
                task,
                foreground,
            },
        )))
    }

    pub(super) fn peer_progress(&self, id: &str, runner: &str) -> String {
        self.jobs
            .values()
            .filter(|j| j.id != id && j.runner == runner && j.rumi && j.life == Life::Inflight)
            .min_by_key(|j| j.seq)
            .map(progress_line)
            .unwrap_or_default()
    }

    pub(super) fn promote(&mut self, _runner: &str) {
        if let Err(message) = self.save_queue() {
            self.note(&message);
            return;
        }
        self.schedule();
    }

    pub(super) fn emit_terminal(&mut self, job: &Job, phase: Phase, text: String) {
        self.archive(job, crate::jobs::phase_name(phase), &text);
        if !job.review_of.is_empty() && text.is_empty() {
            return;
        }
        let watch = job.watch.clone();
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text,
                ts: now_ms(),
            },
            watch.as_deref(),
        );
    }

    /// 客户端/执行者断线。任务类 job 落成 paused（可续跑，不记 error）；
    /// 普通派发仍记「断线取消」，由客户端重连后重发，避免出现第二条链。
    /// 线上仍推 Error「断线取消」给在线客户端，旧客户端据此停止跟踪。
    pub(super) fn end_disconnected(&mut self, job: &Job) {
        if !(job.task || job.managed || !job.review_of.is_empty()) {
            self.emit_terminal(job, Phase::Error, DISCONNECTED.into());
            return;
        }
        // Prog 也会进 hist；ts 取在落盘之前，合并时同 id 以更晚/同时的 log/jobs 为准。
        let ts = now_ms();
        self.archive(job, "paused", &disconnect_pause_note(job, ts));
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase: Phase::Error,
                text: DISCONNECTED.into(),
                ts,
            },
            job.watch.as_deref(),
        );
    }

    /// `/stop` 和普通终态分开。停不进闭环。

    pub(super) fn finish_inflight(
        &mut self,
        host: &str,
        job_id: &str,
        mut phase: Phase,
        mut text: String,
    ) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        if job.isolated_stop {
            phase = Phase::Error;
            text = STOPPED.into();
        }
        if phase == Phase::Error
            && text == crate::agent::copilot::EXECUTION_TOOLS_REQUIRED
            && !job.chat
            && !job.foreground
        {
            self.reject_toolless_job(host, job_id);
            return;
        }
        if phase == Phase::Done && text.is_empty() {
            text = job.answer.clone();
        }
        if !job.submission_id.starts_with("manual-continue:") {
            if let Some(reason) = crate::agent::job_loop::guard_reason(&text) {
                let job = job.clone();
                self.record_guard(&job, &reason);
                return;
            }
        }
        let stop = phase == Phase::Error && text == STOPPED;
        let Some(job) = self.jobs.remove(job_id) else {
            return;
        };
        let runner = job.runner.clone();
        if stop && !job.chat && !job.submission_id.starts_with("manual-continue:") {
            self.main_repo_guards.remove(job_id);
            self.emit_terminal(&job, phase, text);
            self.ack_review(&job);
            self.promote(&runner);
            return;
        }
        self.settle(job, phase, text);
    }

    pub(super) fn settle(&mut self, mut job: Job, phase: Phase, mut full: String) {
        let repo_guard = self.main_repo_guards.remove(&job.id);
        if job.submission_id.starts_with("manual-continue:") {
            let request = crate::task_cli::ContinueRequest::decode(&job.text);
            match request {
                Ok(Some(request)) => {
                    let conclusion = crate::agent::job_loop::public_text(&full);
                    self.emit_terminal(&job, phase, conclusion.clone());
                    if let Some(mut record) = crate::jobs::task::load(&self.data, &request.task_id)
                    {
                        let note = format!(
                            "你说了什么：\n{}\n→ 得到什么结论：\n{conclusion}",
                            request.text
                        );
                        crate::jobs::task::append_log(
                            &self.data,
                            &record.id,
                            "continue_result",
                            None,
                            &job.id,
                            &note,
                        );
                        let n = record
                            .events
                            .last()
                            .map_or(1, |event| event.n.saturating_add(1));
                        record.events.push(crate::jobs::task::TaskStep {
                            n,
                            title: "手动继续：输入 → 结论".into(),
                            summary: note,
                            job_id: job.id.clone(),
                            agent: job.runner.clone(),
                            status: if phase == Phase::Done {
                                crate::jobs::task::StepStatus::Done
                            } else {
                                crate::jobs::task::StepStatus::Failed
                            },
                            started_ms: job.accepted_ms,
                            ended_ms: now_ms(),
                            ..Default::default()
                        });
                        if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                            crate::log_err(&self.data, &format!("继续轮次保存失败：{error}"));
                            self.send_person(
                                &job.asker,
                                &ServerMsg::Err {
                                    message: format!("继续轮次保存失败：{error}"),
                                },
                            );
                        }
                    } else {
                        let message = "原任务记录丢失，继续结论未能回写".to_string();
                        crate::log_err(&self.data, &message);
                        self.send_person(&job.asker, &ServerMsg::Err { message });
                    }
                    self.publish_tasks();
                }
                _ => {
                    self.emit_terminal(&job, Phase::Error, "手动继续请求损坏，未自动续跑".into());
                }
            }
            self.promote(&job.runner);
            return;
        }
        if !job.review_of.is_empty() && self.review_has_pending_gate(&job.review_of) {
            self.archive(&job, "blocked", "原任务待决问题未回答，忽略迟到评审");
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        if let Some(reason) = crate::agent::job_loop::guard_reason(&full) {
            self.record_guard(&job, &reason);
            return;
        }
        if self.is_progress_job(&job) {
            job.task = false;
            job.managed = false;
            job.loop_on = false;
            job.parent.clear();
            self.emit_terminal(&job, phase, crate::agent::job_loop::public_text(&full));
            self.promote(&job.runner);
            return;
        }
        if job.chat {
            self.emit_terminal(&job, phase, crate::agent::job_loop::public_text(&full));
            self.promote(&job.runner);
            return;
        }
        if phase == Phase::Error && full.starts_with(crate::agent::copilot::STARTUP_FAILED) {
            self.emit_terminal(&job, phase, full.clone());
            self.queue_review(&job, phase, &full);
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        // A conversation answer must not become a terminal update of a live task.
        if !job.foreground {
            if let Ok(id) = crate::agent::job_loop::task_id(&full) {
                if !id.is_empty() && id != job.id && id != job.parent {
                    let rows = crate::jobs::query(
                        &self.data,
                        &crate::jobs::JobQuery {
                            id: None,
                            limit: usize::MAX,
                        },
                    );
                    if !crate::jobs::root(&rows, &job.id).is_some_and(|root| root.id == id) {
                        if let Err(error) = self.link_task(&mut job, &id) {
                            let message =
                                format!("{} 已忽略任务关联 {id}：{error}", shown_runner(&job));
                            if job.scope == Scope::Room {
                                self.note(&message);
                            } else {
                                self.send_person(&job.asker, &ServerMsg::Err { message });
                            }
                        }
                    }
                }
            }
        }
        let marked = crate::agent::job_loop::has_marker(&full);
        let source_status = if job.review_of.is_empty() {
            None
        } else {
            crate::agent::job_loop::task_result_status(&job.text)
        };
        let verdict = crate::agent::job_loop::review(&crate::agent::job_loop::Input {
            failed: phase == Phase::Error,
            text: &full,
            loop_on: job.loop_on,
            iter: job.iter,
            max: job.loop_max,
            review: !job.review_of.is_empty(),
            source_status: source_status.as_deref(),
        });
        let mut verdict = verdict;
        if phase == Phase::Done {
            if let Some(guard) = repo_guard.as_ref() {
                if let Some(reason) = self.main_repo_guard_violation(guard) {
                    full = format!("{full}\n\n主仓目录守卫失败：{reason}");
                    verdict = crate::agent::job_loop::Verdict::Blocked {
                        reason: format!("主仓目录守卫失败：{reason}"),
                    };
                }
            }
        }
        let runner = job.runner.clone();
        job.task |= crate::agent::job_loop::is_task(&full)
            || matches!(
                verdict,
                crate::agent::job_loop::Verdict::Continue { .. }
                    | crate::agent::job_loop::Verdict::Handoff { .. }
                    | crate::agent::job_loop::Verdict::Blocked { .. }
            );
        if job.foreground && crate::agent::job_loop::task_id(&full).is_ok_and(|id| !id.is_empty()) {
            job.task = false;
        }
        let verdict = self.enforce_completion_gate(&job, phase, &full, verdict);
        let (verdict, closeout_blocked) =
            self.enforce_fix_card_closeout(&job, phase, &full, verdict);
        let (verdict, question) = if matches!(
            verdict,
            crate::agent::job_loop::Verdict::Blocked { .. }
        ) && job.review_of.is_empty()
            && !closeout_blocked
        {
            match crate::agent::job_loop::question(&full) {
                Ok(Some(question)) => (verdict, Some(question)),
                result => {
                    let error = result.err().unwrap_or_else(|| "缺少 question".into());
                    (
                        crate::agent::job_loop::Verdict::Continue {
                            task: format!(
                                "待决问题尚不可回答：{error}。先判断是否确需用户提供信息、授权或实质决策；\
                                 技术问题自行恢复，已有授权则继续执行。确需用户回答时，\
                                 在 RUMI_LOOP 中补齐 question={{\"prompt\":\"具体缺项或取舍\",\
                                 \"options\":[],\"allow_input\":true}}，有实质选项时再填 options；\
                                 不从旧正文猜选项，不编造用户决策，保留原目标与验收。"
                            ),
                            checkpoint: crate::agent::job_loop::Checkpoint::default(),
                        },
                        None,
                    )
                }
            }
        } else {
            (verdict, None)
        };
        let mut writeback_note: Option<(String, String)> = None;
        if matches!(verdict, crate::agent::job_loop::Verdict::Blocked { .. })
            || (phase == Phase::Done
                && matches!(
                    verdict,
                    crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
                ))
        {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let task_id = crate::jobs::root(&rows, &job.id).map(|row| row.id.as_str());
            if let Err(error) = crate::evidence::Store::new(&self.data).writeback_task(
                &job.id,
                &shown_runner(&job),
                task_id,
                &full,
            ) {
                let message = format!("任务 {} 证据回写失败：{error}", job.id);
                crate::log_err(&self.data, &message);
                if let Some(task_id) = task_id
                    .map(str::to_string)
                    .or_else(|| crate::jobs::task::owner(&self.data, &job.id))
                    .or_else(|| {
                        crate::jobs::task::load(&self.data, &job.id).map(|record| record.id)
                    })
                {
                    if let Some(mut record) = crate::jobs::task::load(&self.data, &task_id) {
                        let note = format!("证据回写失败：{error}");
                        writeback_note = Some((task_id.clone(), note.clone()));
                        if !record.result.lines().any(|line| line.trim() == note) {
                            if !record.result.trim().is_empty() {
                                record.result.push('\n');
                            }
                            record.result.push_str(&note);
                            record.updated_ms = now_ms();
                            if let Err(save_error) = crate::jobs::task::save(&self.data, &record) {
                                crate::log_err(
                                    &self.data,
                                    &format!(
                                        "任务 {} 证据回写失败原因保存失败：{save_error}",
                                        task_id
                                    ),
                                );
                            } else {
                                crate::jobs::task::append_log(
                                    &self.data,
                                    &task_id,
                                    "writeback_error",
                                    None,
                                    &job.id,
                                    &note,
                                );
                            }
                        }
                    }
                }
                self.send_person(&job.asker, &ServerMsg::Err { message });
            }
        }
        if phase == Phase::Done
            && matches!(
                verdict,
                crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
            )
            && job.review_of.is_empty()
        {
            match self.fulfill_confirmation_from_result(&job, &full) {
                Ok(true) => self.publish_tasks(),
                Ok(false) => {}
                Err(message) => {
                    crate::log_err(
                        &self.data,
                        &format!("任务 {} 系统兑现 confirmation 失败：{message}", job.id),
                    );
                    self.send_person(&job.asker, &ServerMsg::Err { message });
                }
            }
        }
        match verdict {
            crate::agent::job_loop::Verdict::Pass => {
                let shown = terminal_line(&job, &full, "已完成");
                self.emit_terminal(&job, phase, shown);
                let relayed = phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Accept => {
                let shown = terminal_line(&job, &full, "已验收");
                self.emit_terminal(&job, phase, shown.clone());
                if job.loop_on || job.task {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, &shown);
                }
                let relayed = !marked
                    && phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Continue { task, checkpoint } => {
                self.spawn_continue(&job, &task, &full, &checkpoint);
            }
            crate::agent::job_loop::Verdict::Handoff { to, task } => {
                let shown = room_line(&full, &task);
                self.emit_terminal(&job, phase, shown);
                self.handoff(&job, &to, &task, &full);
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Blocked { reason } => {
                let duplicate = !job.review_of.is_empty()
                    && crate::jobs::query(
                        &self.data,
                        &crate::jobs::JobQuery {
                            id: Some(job.review_of.clone()),
                            limit: 1,
                        },
                    )
                    .iter()
                    .any(|row| row.phase == "blocked");
                if duplicate {
                    self.archive(&job, "blocked", &reason);
                    self.ack_review(&job);
                    self.promote(&runner);
                    return;
                }
                let linked = match self.followup_source(&job, &full) {
                    Ok(linked) => linked,
                    Err(message) => {
                        self.review_error(&job.asker, &message);
                        self.ack_review(&job);
                        self.promote(&runner);
                        return;
                    }
                };
                let job = &linked;
                let shown = room_line(
                    &full,
                    question
                        .as_ref()
                        .map_or(reason.as_str(), |q| q.prompt.as_str()),
                );
                self.emit_terminal(job, phase, shown);
                if let Some(mut question) = question {
                    let saved = (|| -> Result<(), String> {
                        let task_id = crate::jobs::task::owner(&self.data, &job.id)
                            .ok_or("待决问题找不到原任务")?;
                        let mut record = crate::jobs::task::load(&self.data, &task_id)
                            .ok_or("待决问题的原任务无法读取")?;
                        question.id = job.id.clone();
                        question.version = job.id.clone();
                        crate::jobs::task::archive_confirmation(&mut record);
                        record.confirmation = Some(crate::protocol::TaskConfirmation {
                            question,
                            answer: None,
                            step: 0,
                            withdrawn: false,
                        });
                        record.status = crate::jobs::task::TaskStatus::Blocked;
                        crate::jobs::task::bind_confirmation(&mut record);
                        crate::jobs::task::save(&self.data, &record)
                            .map_err(|error| format!("待决问题保存失败：{error}"))
                    })();
                    if let Err(message) = saved {
                        self.review_error(&job.asker, &message);
                        self.spawn_continue(
                            job,
                            &format!("{message}；核查保存结果后重交原 question，不重做业务操作。"),
                            &full,
                            &crate::agent::job_loop::Checkpoint::default(),
                        );
                        self.promote(&runner);
                        return;
                    }
                }
                self.mark_blocked(job, &reason);
                if let Some(task_id) = crate::jobs::task::owner(&self.data, &job.id) {
                    let cancelled = self.cancel_task_chain_for_followup(&task_id, &job.id);
                    if cancelled > 0 {
                        crate::jobs::task::append_log(
                            &self.data,
                            &task_id,
                            "pending_gate",
                            None,
                            &job.id,
                            &format!("检测到待决，已停止同链 {} 条在途任务", cancelled),
                        );
                    }
                    // This is an automatic stop, not an unanswered user decision.
                    if closeout_blocked {
                        if let Some(mut record) = crate::jobs::task::load(&self.data, &task_id) {
                            record.status = crate::jobs::task::TaskStatus::Blocked;
                            record.result = reason.clone();
                            record.pending.clear();
                            if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                                self.review_error(
                                    &job.asker,
                                    &format!("收尾空转阻断保存失败：{error}"),
                                );
                            }
                        }
                    }
                }
                // 评审自身卡住不再二次 queue_review，避免 review→blocked→review 闭环。
                if job.review_of.is_empty() && !closeout_blocked {
                    self.queue_review(&job, Phase::Blocked, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Error { reason } => {
                self.emit_terminal(&job, Phase::Error, reason);
                self.ack_review(&job);
            }
        }
        if let Some((task_id, note)) = writeback_note {
            if let Some(mut record) = crate::jobs::task::load(&self.data, &task_id) {
                if !record.result.lines().any(|line| line.trim() == note) {
                    if !record.result.trim().is_empty() {
                        record.result.push('\n');
                    }
                    record.result.push_str(&note);
                    record.updated_ms = now_ms();
                    if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                        crate::log_err(
                            &self.data,
                            &format!("任务 {} 证据回写失败原因保存失败：{error}", task_id),
                        );
                    } else {
                        crate::jobs::task::append_log(
                            &self.data,
                            &task_id,
                            "writeback_error",
                            None,
                            &job.id,
                            &note,
                        );
                    }
                }
            }
        }
        self.promote(&runner);
    }

    fn enforce_completion_gate(
        &self,
        job: &Job,
        phase: Phase,
        full: &str,
        verdict: crate::agent::job_loop::Verdict,
    ) -> crate::agent::job_loop::Verdict {
        if phase != Phase::Done
            || !matches!(
                verdict,
                crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
            )
            || !(job.task
                || job.managed
                || !job.parent.is_empty()
                || crate::agent::job_loop::is_task(full))
        {
            return verdict;
        }
        let record = self.task_record_for_gate(job);
        let mut completion_probe = record.clone();
        if let Some(probe) = completion_probe.as_mut() {
            if probe.goal != job.goal {
                probe.goal = job.goal.clone();
            }
            crate::jobs::task::apply_commit_receipt_from_result(probe, full);
        }
        if job.edit
            && job.rumi
            && !job.chat
            && super::scheduler::is_rumi_repo_edit_request(&job.goal)
            && job.review_of.is_empty()
            && job.goal.contains("【修复卡】")
        {
            let task_id = crate::jobs::task::owner(&self.data, &job.id).unwrap_or_else(|| {
                completion_probe
                    .as_ref()
                    .map(|probe| probe.id.clone())
                    .unwrap_or_else(|| job.id.clone())
            });
            let (commit_sha, commit_files, commit_message) = completion_probe
                .as_ref()
                .map(|probe| {
                    (
                        probe.commit_sha.trim().to_string(),
                        probe.commit_files.clone(),
                        probe.commit_message.trim().to_string(),
                    )
                })
                .unwrap_or_default();
            if commit_sha.is_empty() || commit_files.is_empty() {
                return crate::agent::job_loop::Verdict::Continue {
                    task: fix_card_auto_finalize_prompt(
                        &task_id,
                        crate::jobs::task::FIX_CARD_MISSING_COMMIT_RECEIPT_ERROR,
                    ),
                    checkpoint: crate::agent::job_loop::Checkpoint::default(),
                };
            }
            if commit_message.is_empty() || !commit_message.contains(&task_id) {
                return crate::agent::job_loop::Verdict::Continue {
                    task: fix_card_auto_finalize_prompt(
                        &task_id,
                        crate::jobs::task::FIX_CARD_MISSING_TASK_ID_IN_COMMIT_MESSAGE_ERROR,
                    ),
                    checkpoint: crate::agent::job_loop::Checkpoint::default(),
                };
            }
        }
        let implementation = record
            .as_ref()
            .is_some_and(|rec| rec.kind == crate::jobs::task::TaskKind::Planned)
            || looks_like_code_delivery(full);
        if implementation {
            let planned = record.as_ref().is_some_and(|rec| !rec.steps.is_empty());
            if !planned {
                return crate::agent::job_loop::Verdict::Continue {
                    task: "代码实施类任务必须先有 plan；先用 rumi_plan 写出步骤并标注状态，再继续实施并按原验收标准验证。"
                        .into(),
                    checkpoint: crate::agent::job_loop::Checkpoint::default(),
                };
            }
            return verdict;
        }
        if crate::agent::job_loop::has_explicit_conclusion(full) {
            verdict
        } else {
            crate::agent::job_loop::Verdict::Continue {
                task: "分析类任务必须给出明确结论；请补充可交付结论并与证据对应后再提交完成。"
                    .into(),
                checkpoint: crate::agent::job_loop::Checkpoint::default(),
            }
        }
    }

    fn task_record_for_gate(&self, job: &Job) -> Option<crate::jobs::task::TaskRecord> {
        for owner in [job.id.as_str(), job.parent.as_str()]
            .into_iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| crate::jobs::task::owner(&self.data, id))
        {
            if let Some(record) = crate::jobs::task::load(&self.data, &owner) {
                return Some(record);
            }
        }
        crate::jobs::task::load(&self.data, &job.id)
    }

    fn followup_source(&self, job: &Job, full: &str) -> Result<Job, String> {
        let mut linked = job.clone();
        if job.foreground {
            let id = crate::agent::job_loop::task_id(full)?;
            if !id.is_empty() {
                if id == job.id {
                    linked.task = true;
                } else {
                    self.link_task(&mut linked, &id)?;
                }
                if let Some(owner) = crate::jobs::task::owner(&self.data, &id) {
                    if let Some(record) = crate::jobs::task::load(&self.data, &owner) {
                        linked.priority = record.priority;
                        linked.resources = record.resources;
                    }
                }
            }
        }
        Ok(linked)
    }

    fn continue_backoff_ms(iter: u32) -> u64 {
        let exp = iter.saturating_sub(1).min(4);
        let delay = CONTINUE_BACKOFF_BASE_MS.saturating_mul(1u64 << exp);
        delay.min(CONTINUE_BACKOFF_MAX_MS)
    }

    fn technical_continue_reason(task: &str) -> Option<String> {
        let prefix = "技术障碍，不是产品取舍。真实错误：";
        let rest = task.trim().strip_prefix(prefix)?;
        let reason = rest.split('。').next().map(str::trim).unwrap_or_default();
        (!reason.is_empty()).then(|| reason.to_string())
    }

    fn is_preflight_place_or_path_error(reason: &str) -> bool {
        [
            "工作目录不存在",
            "工作目录不是文件夹",
            "上下文文件不存在",
            "上下文不是文件",
            "改用 ~/... 重新挂载",
            "无法解析执行 agent 或机器",
            "未知设备",
            "设备名",
            "不唯一",
        ]
        .iter()
        .any(|needle| reason.contains(needle))
    }

    pub(super) fn spawn_continue(
        &mut self,
        job: &Job,
        task: &str,
        full: &str,
        checkpoint: &crate::agent::job_loop::Checkpoint,
    ) {
        if self.is_progress_job(job) {
            return;
        }
        let source = job;
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        let job = &linked;
        let runner = pinned_runner(job);
        if self.runner_host(&runner).is_none()
            && !(crate::protocol::is_device_agent_target(&runner)
                && self.resolve_runner(Some(&runner)).is_ok())
        {
            self.mark_blocked(job, "执行者不在，没法继续");
            self.queue_review(job, Phase::Blocked, "执行者不在，没法继续");
            self.ack_review(job);
            return;
        }
        let parent = if job.foreground && !job.parent.is_empty() {
            job.parent.clone()
        } else {
            job.id.clone()
        };
        // 同一源任务已有未完成续派时不再叠加（防双 continue），不挡兄弟链/评审真续派。
        if self.jobs.values().any(|active| {
            active.parent == source.id && matches!(active.life, Life::Queued | Life::Inflight)
        }) {
            self.mark_blocked(source, "同链已有未完成续派，不再叠加");
            self.ack_review(source);
            return;
        }
        let owner = crate::jobs::task::owner(&self.data, &parent);
        let mut owner_record = owner
            .as_ref()
            .and_then(|id| crate::jobs::task::load(&self.data, id));
        let technical_reason = Self::technical_continue_reason(task);
        if let (Some(id), Some(record)) = (owner.as_ref(), owner_record.as_ref()) {
            if record.deleted
                || record.status == crate::jobs::task::TaskStatus::Cancelled
                || record.pause_req
            {
                let reason = if record.deleted {
                    "任务已删除，忽略自动续跑"
                } else if record.status == crate::jobs::task::TaskStatus::Cancelled {
                    "任务已停止，忽略自动续跑"
                } else {
                    "任务已暂停，忽略自动续跑"
                };
                crate::jobs::task::append_log(
                    &self.data,
                    id,
                    "continue_ignored",
                    None,
                    &source.id,
                    reason,
                );
                self.ack_review(source);
                return;
            }
        }
        // A pending decision is not an execution attempt; preserve it before counting retries.
        if let Some(id) = &owner {
            if let Some(question) = self.pending_task_question(id) {
                self.pending_gate_notice(source, id, &question);
                self.ack_review(source);
                return;
            }
        }
        if let (Some(id), Some(mut record), Some(reason)) = (
            owner.as_ref(),
            owner_record.clone(),
            technical_reason.clone(),
        ) {
            let reason = reason.trim().to_string();
            let repeated = record.technical_continue_error == reason;
            record.technical_continue_streak = if repeated {
                record.technical_continue_streak.saturating_add(1)
            } else {
                1
            };
            record.technical_continue_error = reason.clone();
            let streak = record.technical_continue_streak;
            record.updated_ms = now_ms();
            if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                self.review_error(&source.asker, &format!("技术错误计数保存失败：{error}"));
                self.ack_review(source);
                return;
            }
            crate::jobs::task::append_log(
                &self.data,
                id,
                "continue_technical",
                None,
                &source.id,
                &format!("检测到第 {streak} 次技术错误：{reason}"),
            );
            if Self::is_preflight_place_or_path_error(&reason) || streak >= 2 {
                let blocked_reason = format!(
                    "停止自动续跑：{reason}；目标执行者 {runner} 需在其挂载设备上执行（离线则等待，不改派）",
                    runner = shown_runner(source)
                );
                record.status = crate::jobs::task::TaskStatus::Blocked;
                record.result = blocked_reason.clone();
                record.pending.clear();
                record.updated_ms = now_ms();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("技术错误阻断保存失败：{error}"));
                    self.ack_review(source);
                    return;
                }
                self.mark_blocked(source, &blocked_reason);
                self.queue_review(source, Phase::Blocked, &blocked_reason);
                self.ack_review(source);
                return;
            }
            owner_record = Some(record);
        } else if let Some(mut record) = owner_record.take() {
            if record.technical_continue_streak != 0 || !record.technical_continue_error.is_empty()
            {
                record.technical_continue_streak = 0;
                record.technical_continue_error.clear();
                record.updated_ms = now_ms();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("技术错误计数重置失败：{error}"));
                    self.ack_review(source);
                    return;
                }
            }
            owner_record = Some(record);
        }
        let empty_public = crate::agent::job_loop::public_text(full).trim().is_empty();
        let had_tool_event = owner_record
            .as_ref()
            .is_some_and(|record| record.events.iter().any(|step| step.job_id == source.id));
        if empty_public && !had_tool_event {
            if let (Some(id), Some(mut record)) = (owner.as_ref(), owner_record.take()) {
                record.empty_continue_streak = record.empty_continue_streak.saturating_add(1);
                let streak = record.empty_continue_streak;
                record.updated_ms = now_ms();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("空返回计数保存失败：{error}"));
                    self.ack_review(source);
                    return;
                }
                crate::jobs::task::append_log(
                    &self.data,
                    id,
                    "continue_empty",
                    None,
                    &source.id,
                    &format!("检测到第 {streak} 次空返回（无正文且无工具事件）"),
                );
                if streak >= 2 {
                    let reason = format!(
                        "执行端连续 {streak} 次空返回（无正文且无工具事件），已转 blocked，停止自动续跑"
                    );
                    record.status = crate::jobs::task::TaskStatus::Blocked;
                    record.result = reason.clone();
                    record.updated_ms = now_ms();
                    if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                        self.review_error(&source.asker, &format!("空返回阻断保存失败：{error}"));
                        self.ack_review(source);
                        return;
                    }
                    self.mark_blocked(source, &reason);
                    if let Some(mut blocked) = crate::jobs::task::load(&self.data, id) {
                        blocked.status = crate::jobs::task::TaskStatus::Blocked;
                        blocked.result = reason.clone();
                        blocked.updated_ms = now_ms();
                        if let Err(error) = crate::jobs::task::save(&self.data, &blocked) {
                            self.review_error(
                                &source.asker,
                                &format!("空返回阻断回写失败：{error}"),
                            );
                            self.ack_review(source);
                            return;
                        }
                    }
                    self.queue_review(source, Phase::Blocked, &reason);
                    self.ack_review(source);
                    return;
                }
                owner_record = Some(record);
            }
        } else if let Some(mut record) = owner_record.take() {
            if record.empty_continue_streak != 0 {
                record.empty_continue_streak = 0;
                record.updated_ms = now_ms();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("空返回计数重置失败：{error}"));
                    self.ack_review(source);
                    return;
                }
            }
            owner_record = Some(record);
        }
        let mut goal = job.goal.clone();
        if let Some(id) = &owner {
            let record = owner_record
                .clone()
                .or_else(|| crate::jobs::task::load(&self.data, id));
            // Only user context updates change requirements; execution steps stay in the prompt.
            if source.foreground
                || record
                    .as_ref()
                    .is_some_and(|record| source.iter == 1 && source.goal != record.goal)
            {
                match crate::jobs::task::merge_requirement(
                    &self.data,
                    id,
                    crate::jobs::task::RequirementUpdate {
                        source: source.id.clone(),
                        round: source.iter,
                        text: source.goal.clone(),
                        acceptance: if source.foreground {
                            checkpoint.acceptance.clone()
                        } else {
                            String::new()
                        },
                    },
                ) {
                    Ok(record) => goal = record.goal,
                    Err(message) => {
                        self.send_person(&source.asker, &ServerMsg::Err { message });
                        return;
                    }
                }
            } else if let Some(record) = record {
                goal = record.goal;
            }
        }
        let aide_wait = match crate::agent::job_loop::aide_wait_request(full) {
            Ok(Some((request, marker))) => {
                Some(crate::agent::aide_poll::HubWait::new(request, marker))
            }
            Ok(None) => None,
            Err(message) => {
                self.review_error(&source.asker, &format!("AIDE 等待参数无效：{message}"));
                self.ack_review(source);
                return;
            }
        };
        self.archive(
            source,
            if job.foreground && !job.parent.is_empty() {
                "accepted"
            } else {
                "continue"
            },
            "",
        );
        let next = crate::agent::job_loop::continuation_task(
            &goal,
            task,
            full,
            checkpoint,
            job.iter.saturating_add(1),
        );
        let mut flags = AskFlags::task(job.watch.clone());
        flags.edit = job.edit;
        flags.rumi = job.rumi;
        flags.relay_path = job.relay_path.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.loop_total = job.loop_total;
        flags.parent = parent.clone();
        flags.submission_id = job.submission_id.clone();
        flags.iter = job.iter.saturating_add(1);
        flags.task = job.task;
        flags.managed = job.managed;
        flags.review_of = job.review_of.clone();
        flags.continue_of = Some(job.id.clone());
        flags.goal = Some(goal);
        flags.priority = job.priority;
        flags.resources = job.resources.clone();
        flags.depends_on = job.depends_on.clone();
        flags.aide_wait = aide_wait;
        let technical_backoff = technical_reason.is_some();
        if let Some(id) = owner {
            let has_active_chain = self.jobs.values().any(|active| {
                !active.foreground
                    && !active.chat
                    && crate::jobs::task::owner(&self.data, &active.id).as_deref() == Some(&id)
            });
            if has_active_chain {
                if source.foreground {
                    let cancelled = self.cancel_task_chain_for_followup(&id, &source.id);
                    crate::jobs::task::append_log(
                        &self.data,
                        &id,
                        "followup_restart",
                        None,
                        &source.id,
                        &format!("追问触发 cancel+重发，已取消 {} 条在途任务", cancelled),
                    );
                } else {
                    let Some(mut record) = crate::jobs::task::load(&self.data, &id) else {
                        self.review_error(&source.asker, "续派任务记录无法读取");
                        return;
                    };
                    record.pending.push(crate::jobs::task::PendingContinuation {
                        parent: parent.clone(),
                        runner: runner.clone(),
                        text: next,
                        ready_at_ms: now_ms() + Self::continue_backoff_ms(source.iter),
                        iter: flags.iter,
                        loop_on: flags.loop_on,
                        loop_max: flags.loop_max,
                        loop_total: flags.loop_total,
                        watch: flags.watch,
                        relay_path: flags.relay_path,
                        edit: flags.edit,
                        rumi: flags.rumi,
                        review_of: flags.review_of,
                        submission_id: flags.submission_id,
                        to: job.to.clone(),
                    });
                    record.status = crate::jobs::task::TaskStatus::Running;
                    if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                        self.review_error(&source.asker, &format!("续派待办保存失败：{error}"));
                    }
                    self.publish_tasks();
                    return;
                }
            }
            if technical_backoff {
                let Some(mut record) = crate::jobs::task::load(&self.data, &id) else {
                    self.review_error(&source.asker, "续派任务记录无法读取");
                    return;
                };
                record.pending.push(crate::jobs::task::PendingContinuation {
                    parent: parent.clone(),
                    runner: runner.clone(),
                    text: next,
                    ready_at_ms: now_ms() + Self::continue_backoff_ms(source.iter),
                    iter: flags.iter,
                    loop_on: flags.loop_on,
                    loop_max: flags.loop_max,
                    loop_total: flags.loop_total,
                    watch: flags.watch,
                    relay_path: flags.relay_path,
                    edit: flags.edit,
                    rumi: flags.rumi,
                    review_of: flags.review_of,
                    submission_id: flags.submission_id,
                    to: job.to.clone(),
                });
                record.status = crate::jobs::task::TaskStatus::Running;
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("续派待办保存失败：{error}"));
                    return;
                }
                self.publish_tasks();
                return;
            }
        }
        self.assign(&runner, job.scope, &job.asker, job.to.clone(), next, flags);
    }

    fn cancel_task_chain_for_followup(&mut self, task_id: &str, requester_job: &str) -> usize {
        let mut cancelled = 0usize;
        let mut queued = Vec::new();
        for (id, job) in &self.jobs {
            if job.id == requester_job
                || job.foreground
                || job.chat
                || crate::jobs::task::owner(&self.data, id).as_deref() != Some(task_id)
            {
                continue;
            }
            queued.push((id.clone(), job.life == Life::Inflight));
        }
        for (id, inflight) in queued {
            if inflight {
                if let Some(job) = self.jobs.get_mut(&id) {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_to(&host, &ServerMsg::Cancel { job_id });
                    cancelled += 1;
                }
                continue;
            }
            if let Some(job) = self.jobs.remove(&id) {
                self.emit_terminal(&job, Phase::Error, STOPPED.into());
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            if let Err(error) = self.save_queue() {
                crate::log_err(&self.data, &format!("重发前取消旧任务保存失败：{error}"));
            }
        }
        cancelled
    }

    pub(super) fn task_has_pending_gate(&self, task_id: &str) -> bool {
        self.pending_task_question(task_id).is_some()
    }

    fn pending_task_question(&self, task_id: &str) -> Option<crate::protocol::TaskQuestion> {
        let record = crate::jobs::task::load(&self.data, task_id)?;
        crate::jobs::control::pending_confirmation(&record).map(|c| c.question.clone())
    }

    fn pending_gate_notice(
        &mut self,
        job: &Job,
        task_id: &str,
        question: &crate::protocol::TaskQuestion,
    ) {
        let reason = format!("{} 待确认", question.prompt);
        let key = format!("{}：{reason}", question.version);
        let seen = crate::jobs::task::read_log(&self.data, task_id)
            .iter()
            .any(|line| {
                line["event"] == "confirmation_notice"
                    && line["job_id"] == question.id
                    && line["note"] == key
            });
        if !seen {
            crate::jobs::task::append_log(
                &self.data,
                task_id,
                "confirmation_notice",
                None,
                &question.id,
                &key,
            );
            self.note(&reason);
        }
        self.tell(job, Phase::Blocked, &question.prompt);
    }

    pub(super) fn handoff(&mut self, job: &Job, to: &str, task: &str, full: &str) {
        let Some(target) = canon_agent(to) else {
            self.mark_blocked(job, "交接目标无效");
            self.queue_review(job, Phase::Blocked, "交接目标无效");
            return;
        };
        let sender = shown_runner(job);
        if target == RUMI && !job.rumi && job.scope == Scope::Room {
            self.archive(job, "handoff", task);
            self.queue_review(job, Phase::Handoff, full);
            return;
        }
        if target == sender || job.relay_path.iter().any(|name| name == &target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return;
        }
        if self.runner_host(&target).is_none() {
            let why = crate::agent::backends::offline_reason(&target, self.counts(&target));
            self.mark_blocked(job, &why);
            self.queue_review(job, Phase::Blocked, &why);
            return;
        }
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        self.archive(job, "handoff", &format!("{target} {task}"));
        self.tell(job, Phase::Handoff, &format!("交给 {target}"));
        let mut path = job.relay_path.clone();
        path.push(sender.clone());
        self.note(&dispatch_notice(&sender, &format!("[{}] {task}", job.id)));
        let mut flags = AskFlags::task(None);
        flags.relay_path = path;
        flags.parent = if job.foreground && !linked.parent.is_empty() {
            linked.parent.clone()
        } else {
            job.id.clone()
        };
        flags.loop_on = true;
        flags.loop_max = job.loop_max;
        flags.task = linked.task;
        flags.managed = linked.managed;
        flags.goal = Some(linked.goal.clone());
        flags.priority = linked.priority;
        flags.resources = linked.resources.clone();
        let prompt = handoff_prompt(&job.id, &sender, &job.text, task);
        self.assign(&target, Scope::Room, &sender, None, prompt, flags);
    }

    pub(super) fn mark_blocked(&mut self, job: &Job, reason: &str) {
        let pending = crate::jobs::task::owner(&self.data, &job.id).and_then(|id| {
            self.pending_task_question(&id)
                .map(|question| (id, question))
        });
        self.archive(job, "blocked", reason);
        if let Some((id, question)) = pending {
            self.pending_gate_notice(job, &id, &question);
        } else {
            self.tell(job, Phase::Blocked, reason);
        }
    }

    /// 只打给静默派发方。房间正文仍是 Done / Error 那一行。

    pub(super) fn tell(&mut self, job: &Job, phase: Phase, text: &str) {
        let Some(watch) = job.watch.as_deref() else {
            return;
        };
        self.send_to(
            watch,
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: text.to_string(),
                ts: now_ms(),
            },
        );
    }

    pub(super) fn relay_answer(&mut self, job: &Job, text: &str) -> bool {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return false;
        };
        let mut names = self.agents();
        names.extend(["rumi".to_string(), "copilot".to_string()]);
        names.extend(self.mounts.keys().cloned());
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        names.dedup();
        let separator = |c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c);
        let Some((target, body)) = names.iter().find_map(|name| {
            let rest = address.strip_prefix(name.as_str())?;
            if !rest.is_empty() && !rest.starts_with(separator) {
                return None;
            }
            let target = if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            };
            Some((target.to_string(), rest.trim_start_matches(separator)))
        }) else {
            return false;
        };
        let sender = shown_runner(job);
        if body.is_empty() {
            return false;
        }
        if target == sender {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if target == RUMI && !job.rumi && job.task {
            self.queue_review(job, Phase::Done, text);
            return true;
        }
        if job.relay_path.contains(&target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if self.runner_host(&target).is_none() {
            self.note(&format!(
                "{sender} → {target} 未派发：{}",
                crate::agent::backends::offline_reason(&target, self.counts(&target))
            ));
            return false;
        }
        let mut relay_path = job.relay_path.clone();
        relay_path.push(sender.clone());
        let mut flags = AskFlags::task(None);
        flags.relay_path = relay_path;
        flags.parent = job.id.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.task = job.task;
        flags.managed = job.managed;
        self.note(&dispatch_notice(&sender, body));
        self.assign(&target, Scope::Room, &sender, None, body.to_string(), flags)
            .is_some()
    }

    pub(super) fn publish(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        let ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } = msg
        else {
            return;
        };
        let hist = Hist::Prog {
            job_id: job_id.clone(),
            scope: *scope,
            asker: asker.clone(),
            runner: runner.clone(),
            to: to.clone(),
            phase: *phase,
            text: text.clone(),
            ts: *ts,
        };
        if *scope == Scope::Room {
            self.push_room(hist);
        } else if let Some(other) = to.as_deref().or(Some(asker.as_str())) {
            self.push_dm(asker, other, hist);
        }
        self.relay_prog(msg, watch);
    }
}

/// 转交给下一棒的完整 prompt：交接说明 + 来源引用 + 原任务全文。不截断。
pub(super) fn handoff_prompt(
    source_id: &str,
    sender: &str,
    source_text: &str,
    task: &str,
) -> String {
    let mut out = task.trim().to_string();
    out.push_str(&format!(
        "\n\n---\n来源任务：{source_id}（来自 {sender}）\n回溯全文：rumi jobs show {source_id}"
    ));
    let original = source_text.trim();
    if !original.is_empty() && original != task.trim() {
        out.push_str("\n原任务全文：\n");
        out.push_str(original);
    }
    out
}

#[cfg(test)]
mod handoff_prompt_tests {
    use super::handoff_prompt;

    #[test]
    fn handoff_prompt_carries_source_and_full_text() {
        let long = "订位要求：".to_string() + &"细节".repeat(2_000);
        let p = handoff_prompt("1a19b49e7e0-13", "rumi-bot", &long, "去订餐厅");
        assert!(p.starts_with("去订餐厅"));
        assert!(p.contains("来源任务：1a19b49e7e0-13（来自 rumi-bot）"));
        assert!(p.contains("rumi jobs show 1a19b49e7e0-13"));
        assert!(p.ends_with(&long));
    }
}

#[cfg(test)]
mod progress_query_tests {
    use super::*;

    async fn hub() -> Hub {
        start_hub(
            "127.0.0.1",
            0,
            String::new(),
            std::env::temp_dir().join(format!("rumi-progress-fiction-{}", nid())),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn execution_job_toolless_rejection_reroutes_same_device_without_handoff() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mut hosts = Vec::new();
            for (device, session) in [
                ("fiction-device", ""),
                ("fiction-other-device", crate::client::runner::SESSION),
                ("fiction-device", crate::client::runner::SESSION),
            ] {
                let out = Outbox::new();
                let (key, _) = inner
                    .join(
                        &out,
                        ClientMsg::Join {
                            name: "fiction-owner".into(),
                            token: String::new(),
                            agent: true,
                            editor: true,
                            silent: false,
                            device: device.into(),
                            client_kind: crate::protocol::ClientKind::Desktop,
                            session: session.into(),
                        },
                    )
                    .unwrap();
                hosts.push((key, out));
            }
            let runner = "fiction-owner/fiction-device/rumi-bot";
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            let id = inner
                .assign(
                    runner,
                    Scope::Room,
                    "fiction-requester",
                    None,
                    "清理 cron 页面里的任务".into(),
                    flags,
                )
                .unwrap();
            assert_eq!(inner.jobs[&id].host, hosts[0].0);
            assert!(hosts[0].1.inner.lock().unwrap().q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                ServerMsg::Job { job_id, task: true, rumi: true, edit: false, foreground: false, .. }
                    if job_id == id
            )));
            inner.finish_inflight(
                &hosts[0].0,
                &id,
                Phase::Error,
                crate::agent::copilot::EXECUTION_TOOLS_REQUIRED.into(),
            );
            assert_eq!(inner.jobs.len(), 1);
            assert_eq!(inner.jobs[&id].host, hosts[2].0);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(inner.jobs[&id].runner, runner);
            assert!(inner.reviews.is_empty());
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert!(record.confirmation.is_none());
            assert!(record.pending.is_empty());
            inner.finish_inflight(
                &hosts[2].0,
                &id,
                Phase::Error,
                crate::agent::copilot::EXECUTION_TOOLS_REQUIRED.into(),
            );
            assert!(inner.jobs[&id].life == Life::Queued);
            assert!(inner
                .waiting_reason(&inner.jobs[&id])
                .unwrap()
                .contains("等待同设备带工具执行席位"));
            assert!(inner.reviews.is_empty());
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert!(record.confirmation.is_none());
            assert!(record.pending.is_empty());
            // A new connection can restore tools; an old generation's rejection
            // must not quarantine that device forever.
            inner
                .join(
                    &hosts[2].1,
                    ClientMsg::Join {
                        name: "fiction-owner".into(),
                        token: String::new(),
                        agent: true,
                        editor: true,
                        silent: false,
                        device: "fiction-device".into(),
                        client_kind: crate::protocol::ClientKind::Desktop,
                        session: crate::client::runner::SESSION.into(),
                    },
                )
                .unwrap();
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(inner.jobs[&id].host, hosts[2].0);
            // Late output from the rejected session must not settle the rerouted job.
            inner.finish_inflight(&hosts[0].0, &id, Phase::Done, "late".into());
            assert_eq!(inner.jobs[&id].host, hosts[2].0);
            let next = inner
                .assign(
                    runner,
                    Scope::Room,
                    "fiction-requester",
                    None,
                    "保存 cron 清理结果".into(),
                    AskFlags::task(None),
                )
                .unwrap();
            assert_eq!(inner.jobs[&next].host, hosts[2].0);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_publication_uses_cache_without_per_task_disk_reads() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            crate::jobs::enable_cache(&data);
            inner.clients.insert("fiction-owner".into(), Outbox::new());
            inner.task_subscribers.insert("fiction-owner".into());
            for index in 0..220 {
                let id = format!("fiction-cache-{index}");
                let ts = now_ms().saturating_add(index as u64);
                let rec = crate::jobs::task::TaskRecord {
                    id: id.clone(),
                    title: format!("虚构任务 {index}"),
                    goal: format!("虚构目标 {index}"),
                    source: crate::jobs::task::TaskSource {
                        kind: crate::jobs::task::SourceKind::Chat,
                        from: "fiction-owner".into(),
                        ..Default::default()
                    },
                    status: crate::jobs::task::TaskStatus::Queued,
                    runner: "fiction-worker".into(),
                    scope: "room".into(),
                    created_ms: ts,
                    updated_ms: ts,
                    ..Default::default()
                };
                crate::jobs::task::save(&data, &rec).unwrap();
                crate::jobs::persist_meta(
                    &data,
                    &id,
                    "fiction-owner",
                    "fiction-worker",
                    "queued",
                    &rec.goal,
                    "",
                    ts,
                    "",
                    0,
                    "managed_task",
                    "room",
                    "",
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
        let baseline = crate::jobs::disk_reads(&data);
        {
            let inner = hub.inner.lock().await;
            for _ in 0..8 {
                inner.publish_tasks();
            }
            inner.send_tasks("fiction-owner");
        }
        tokio::time::sleep(std::time::Duration::from_millis(260)).await;
        assert_eq!(crate::jobs::disk_reads(&data), baseline);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[cfg(test)]
    mod fix_card_completion_gate_tests {
        use super::*;

        async fn hub() -> Hub {
            start_hub(
                "127.0.0.1",
                0,
                String::new(),
                std::env::temp_dir().join(format!("rumi-fix-card-gate-{}", nid())),
            )
            .await
            .unwrap()
        }

        fn fix_card_goal() -> String {
            "【修复卡】\n标题：修复示例\n现象：示例现象\n规则：修复 src/hub/jobs.rs\n定向测试：cargo test fix_card".into()
        }

        fn assign_fix_card(inner: &mut Inner, runner: &str, edit: bool, rumi: bool) -> String {
            let mut target_runner = runner.to_string();
            if rumi {
                let device = "fiction-device";
                inner
                    .join(
                        &Outbox::new(),
                        ClientMsg::Join {
                            name: "fiction-owner".into(),
                            token: String::new(),
                            agent: true,
                            editor: true,
                            silent: false,
                            device: device.into(),
                            client_kind: ClientKind::Desktop,
                            session: "fix-card-gate".into(),
                        },
                    )
                    .unwrap();
                target_runner = crate::protocol::device_agent_target("fiction-owner", device, RUMI);
            } else {
                inner.clients.insert(runner.into(), Outbox::new());
            }
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            flags.edit = edit;
            flags.rumi = rumi;
            flags.goal = Some(fix_card_goal());
            inner
                .assign(
                    &target_runner,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "请修复 src/hub/jobs.rs".into(),
                    flags,
                )
                .unwrap()
        }

        fn git(repo: &Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
            String::from_utf8(output.stdout).unwrap().trim().into()
        }

        fn closeout_fixture(inner: &mut Inner) -> (String, PathBuf) {
            let root = assign_fix_card(inner, RUMI, true, true);
            let repo = inner.data.join("fiction-repository");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "--initial-branch=main"]);
            git(&repo, &["config", "user.name", "Fiction Pilot"]);
            git(&repo, &["config", "user.email", "pilot@example.invalid"]);
            std::fs::write(repo.join("fiction.rs"), "before\n").unwrap();
            git(&repo, &["add", "fiction.rs"]);
            git(&repo, &["commit", "-m", "fiction baseline"]);
            git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
            inner.mounts.insert(
                inner.jobs[&root].runner.clone(),
                crate::agent::backends::Mount {
                    owner: "fiction-owner".into(),
                    cwd: repo.display().to_string(),
                    context: String::new(),
                },
            );
            (root, repo)
        }

        fn finish_round(inner: &mut Inner, root: &str, full: &str) {
            let job = inner
                .jobs
                .values()
                .find(|job| {
                    job.review_of.is_empty()
                        && crate::jobs::task::owner(&inner.data, &job.id).as_deref() == Some(root)
                })
                .expect("expected an executable continuation")
                .clone();
            assert!(job.life == Life::Inflight);
            inner.finish_inflight(&job.host, &job.id, Phase::Done, full.into());
        }

        #[tokio::test]
        async fn fix_card_closeout_two_unchanged_rounds_block_without_question_or_review() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let (root, _) = closeout_fixture(&mut inner);
                let full =
                    "结论：无新增改动。\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}";
                finish_round(&mut inner, &root, full);
                assert!(inner
                    .jobs
                    .values()
                    .any(|job| job.text.contains("按机制自动收尾")));
                finish_round(&mut inner, &root, full);
                let next = inner
                    .jobs
                    .values()
                    .find(|job| job.review_of.is_empty())
                    .unwrap();
                assert!(next.text.contains("沿用已下发的收尾规则"));
                assert!(!next.text.contains("按机制自动收尾"));
                finish_round(&mut inner, &root, full);
                let record = crate::jobs::task::load(&data, &root).unwrap();
                assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
                assert!(record.result.contains("连续两轮无新证据"));
                assert!(record.confirmation.is_none());
                assert!(record.pending.is_empty());
                assert!(
                    inner.jobs.is_empty(),
                    "must not queue another continuation or review"
                );
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }

        #[tokio::test]
        async fn fix_card_closeout_commit_on_main_accepts_even_a_continue() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let (root, repo) = closeout_fixture(&mut inner);
                let message = format!("修复({root})：定向验收通过");
                std::fs::write(repo.join("fiction.rs"), "after\n").unwrap();
                git(&repo, &["add", "fiction.rs"]);
                git(&repo, &["commit", "-m", &message]);
                let sha = git(&repo, &["rev-parse", "HEAD"]);
                let full = format!(
                    "结论：修复完成。\nRUMI_COMMIT {}\nRUMI_LOOP {{\"decision\":\"continue\",\"kind\":\"task\",\"task\":\"核对收尾\"}}",
                    serde_json::json!({"sha":sha,"message":message,"files":["fiction.rs"]})
                );
                let job = inner.jobs[&root].clone();
                let verdict = crate::agent::job_loop::Verdict::Continue {
                    task: "核对收尾".into(),
                    checkpoint: Default::default(),
                };
                assert!(
                    matches!(
                        inner
                            .enforce_fix_card_closeout(&job, Phase::Done, &full, verdict)
                            .0,
                        crate::agent::job_loop::Verdict::Continue { .. }
                    ),
                    "a local-only commit is not delivered"
                );
                git(&repo, &["update-ref", "refs/remotes/origin/main", &sha]);
                git(
                    &repo,
                    &["commit", "--allow-empty", "-m", "fiction later commit"],
                );
                git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
                let mut record = crate::jobs::task::load(&data, &root).unwrap();
                crate::jobs::task::apply_commit_receipt_from_result(&mut record, &full);
                crate::jobs::task::save(&data, &record).unwrap();
                finish_round(
                    &mut inner,
                    &root,
                    "结论：提交已交付。\nRUMI_LOOP {\"decision\":\"continue\",\"kind\":\"task\",\"task\":\"核对收尾\"}",
                );
                let record = crate::jobs::task::load(&data, &root).unwrap();
                assert_eq!(record.status, crate::jobs::task::TaskStatus::Done);
                assert_eq!(record.commit_sha, sha);
                assert!(!inner.jobs.values().any(|job| job.review_of.is_empty()));
                assert!(record.pending.is_empty());
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }

        #[tokio::test]
        async fn fix_card_closeout_new_test_and_change_evidence_reset_streak() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let (root, repo) = closeout_fixture(&mut inner);
                let job = inner.jobs[&root].clone();
                let observe = |inner: &mut Inner, text: &str| {
                    inner
                        .enforce_fix_card_closeout(
                            &job,
                            Phase::Done,
                            text,
                            crate::agent::job_loop::Verdict::Accept,
                        )
                        .0
                };
                let full =
                    "结论：无新增改动。\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}";
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                let tested = format!(
                    "结论：定向测试通过。\nRUMI_EVIDENCE {}\nRUMI_LOOP {{\"decision\":\"continue\",\"kind\":\"task\",\"task\":\"补齐提交\"}}",
                    serde_json::json!({"source":"baseline","object":"fiction-repository",
                        "version":"fiction-version","summary":"cargo test fiction_case: passed"})
                );
                assert!(matches!(
                    observe(&mut inner, &tested),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                assert!(matches!(
                    observe(&mut inner, &tested),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                std::fs::write(repo.join("fiction.rs"), "after\n").unwrap();
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                git(&repo, &["add", "fiction.rs"]);
                git(&repo, &["commit", "-m", "fiction new evidence"]);
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Continue { .. }
                ));
                assert!(matches!(
                    observe(&mut inner, full),
                    crate::agent::job_loop::Verdict::Blocked { .. }
                ));
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }

        #[test]
        fn fix_card_closeout_replayed_evidence_does_not_reset_streak() {
            let mut state = FixCardCloseout::default();
            state.observe(vec!["fiction-test: passed".into(), "fiction-commit".into()]);
            state.observe(vec!["fiction-test: passed".into()]);
            state.observe(vec!["fiction-commit".into(), "fiction-test: passed".into()]);
            assert_eq!(state.empty_rounds, 2);
            state.observe(vec!["fiction-new-commit".into()]);
            assert_eq!(state.empty_rounds, 0);
        }

        #[tokio::test]
        async fn rumi_fix_card_done_without_commit_receipt_turns_into_continue() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let root = assign_fix_card(&mut inner, RUMI, true, true);
                let host = inner.jobs[&root].host.clone();
                inner.finish_inflight(
                    &host,
                    &root,
                    Phase::Done,
                    "结论：修复完成并验收通过。\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}".into(),
                );
                let record = crate::jobs::task::load(&data, &root).unwrap();
                let followup_text = inner
                    .jobs
                    .values()
                    .find(|job| job.parent == root)
                    .map(|job| job.text.clone())
                    .or_else(|| record.pending.first().map(|pending| pending.text.clone()))
                    .expect("should schedule auto finalize continuation");
                assert!(followup_text.contains("按机制自动收尾"), "{followup_text}");
                assert!(
                    followup_text.contains("在本卡独立 worktree 修改"),
                    "{followup_text}"
                );
                assert!(
                    !followup_text.contains("主目录 main 仅提交本卡改动"),
                    "{followup_text}"
                );
                assert!(
                    !followup_text.contains("不建 worktree/PR"),
                    "{followup_text}"
                );
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(root),
                        limit: 1,
                    },
                );
                assert_eq!(rows[0].phase, "continue");
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }

        #[tokio::test]
        async fn rumi_fix_card_done_with_commit_message_missing_task_id_turns_into_continue() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let root = assign_fix_card(&mut inner, RUMI, true, true);
                let host = inner.jobs[&root].host.clone();
                let full = "结论：修复完成并验收通过。\nRUMI_COMMIT {\"sha\":\"12e20ca73e9087eda08ea9beca1785ba84135558\",\"message\":\"fix: 验收通过\",\"files\":[\"src/hub/jobs.rs\"]}\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}";
                inner.finish_inflight(&host, &root, Phase::Done, full.into());
                let record = crate::jobs::task::load(&data, &root).unwrap();
                let followup_text = inner
                    .jobs
                    .values()
                    .find(|job| job.parent == root)
                    .map(|job| job.text.clone())
                    .or_else(|| record.pending.first().map(|pending| pending.text.clone()))
                    .expect("should enforce card-id commit message");
                assert!(followup_text.contains("提交信息必须含任务卡号"));
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(root),
                        limit: 1,
                    },
                );
                assert_eq!(rows[0].phase, "continue");
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }

        #[tokio::test]
        async fn non_rumi_repo_edit_tasks_are_not_forced_into_auto_finalize() {
            let hub = hub().await;
            let data;
            {
                let mut inner = hub.inner.lock().await;
                data = inner.data.clone();
                let root = assign_fix_card(&mut inner, "fiction-worker", false, false);
                inner.finish_inflight(
                    "fiction-worker",
                    &root,
                    Phase::Done,
                    "结论：完成\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}".into(),
                );
                assert!(!inner
                    .jobs
                    .values()
                    .any(|job| job.text.contains("按机制自动收尾")));
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(root),
                        limit: 1,
                    },
                );
                assert_ne!(rows[0].phase, "continue");
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    fn task(inner: &mut Inner) -> String {
        inner
            .clients
            .insert("fiction-executor".into(), Outbox::new());
        inner
            .clients
            .insert("fiction-dialogue".into(), Outbox::new());
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        let id = inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "整理星砂档案".into(),
                flags,
            )
            .unwrap();
        let mut record = crate::jobs::task::load(&inner.data, &id).unwrap();
        record.title = "merge-fiction-1".into();
        crate::jobs::task::save(&inner.data, &record).unwrap();
        id
    }

    #[tokio::test]
    async fn writeback_failure_reason_is_persisted_on_task_result() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = task(&mut inner);
            let host = inner.jobs[&root].host.clone();
            let full = format!(
                "结论：完成。\n{}{{\nRUMI_LOOP {{\"decision\":\"done\",\"kind\":\"task\",\"task_id\":\"{}\"}}",
                crate::evidence::MARK,
                root
            );
            inner.finish_inflight(&host, &root, Phase::Done, full);
            let record = crate::jobs::task::load(&data, &root).unwrap();
            assert_eq!(record.status, crate::jobs::task::TaskStatus::Done);
            assert!(
                record.result.contains("证据回写失败："),
                "{}",
                record.result
            );
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let shown = crate::jobs::task::view(&data, &rows, "fiction-owner")
                .into_iter()
                .find(|task| task.id == root)
                .unwrap();
            assert!(shown.result.contains("证据回写失败："), "{}", shown.result);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn preference_injection_dispatch_uses_owner_goal_not_room_history() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let relevant = crate::prefs::add_active(
                &data,
                "fiction-owner",
                "按星砂验收",
                None,
                None,
                &["星砂".into()],
            )
            .unwrap();
            crate::prefs::add_active(
                &data,
                "fiction-owner",
                "月影展示",
                None,
                None,
                &["月影".into()],
            )
            .unwrap();
            crate::prefs::add_active(
                &data,
                "fiction-executor",
                "执行者私人规则",
                None,
                None,
                &["星砂".into()],
            )
            .unwrap();
            let id = task(&mut inner);
            inner.clients.insert("fiction-owner".into(), Outbox::new());
            inner.on_client(
                "fiction-owner",
                ClientMsg::Say {
                    text: "月影界面是另一项工作".into(),
                    ask: false,
                    runner: None,
                    id: "fiction-history".into(),
                },
            );
            let job = inner.jobs.get_mut(&id).unwrap();
            job.goal = "整理星砂档案".into();
            job.text = "继续".into();
            job.asker = "fiction-executor".into();
            let (_, request) = inner.job_request(&id).unwrap().unwrap();
            let ServerMsg::Job { transcript, .. } = request else {
                panic!("expected job")
            };
            let payload = transcript
                .iter()
                .find(|line| line.from == crate::prefs::INJECTION_FROM)
                .unwrap();
            let entries: Vec<crate::prefs::InjectedPref> =
                serde_json::from_str(&payload.text).unwrap();
            assert!(transcript
                .iter()
                .any(|line| line.text.contains("月影界面是另一项工作")));
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, relevant.id);
            let job = inner.jobs.get_mut(&id).unwrap();
            job.chat = true;
            let (_, request) = inner.job_request(&id).unwrap().unwrap();
            let ServerMsg::Job { transcript, .. } = request else {
                panic!("expected job")
            };
            assert!(!transcript
                .iter()
                .any(|line| line.from == crate::prefs::INJECTION_FROM));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn job_request_still_includes_task_state_when_owner_link_missing() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = task(&mut inner);
            let _ = std::fs::remove_file(data.join("task").join("job").join(&id));
            let (_, request) = inner.job_request(&id).unwrap().unwrap();
            let ServerMsg::Job { transcript, .. } = request else {
                panic!("expected job")
            };
            assert!(transcript
                .iter()
                .any(|line| line.from == crate::jobs::context::STATE_FROM));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn similar_tasks_auto_merge_into_non_terminal_task() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("fiction-owner".into(), Outbox::new());
            inner
                .clients
                .insert("fiction-executor".into(), Outbox::new());
            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "Current 页面三个点下方要空一行".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            assert_eq!(crate::jobs::task::list(&data).len(), 1);
            let first = crate::jobs::task::list(&data).pop().unwrap();
            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "三个点上下都应该要一行".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            let records = crate::jobs::task::list(&data);
            assert_eq!(records.len(), 1);
            let merged = &records[0];
            assert_eq!(merged.id, first.id);
            assert_eq!(merged.requirement_updates.len(), 1);
            assert_eq!(merged.requirement_updates[0].text, "三个点上下都应该要一行");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn auto_merge_skips_different_asker_executor_or_terminal_task() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("fiction-owner".into(), Outbox::new());
            inner.clients.insert("fiction-peer".into(), Outbox::new());
            inner
                .clients
                .insert("fiction-executor".into(), Outbox::new());
            inner
                .clients
                .insert("fiction-other-executor".into(), Outbox::new());

            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "Current 页面三个点下方要空一行".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            assert_eq!(crate::jobs::task::list(&data).len(), 1);
            inner.start_independent(
                "fiction-peer",
                "fiction-peer",
                "三个点上下都应该要一行".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            assert_eq!(crate::jobs::task::list(&data).len(), 2);

            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "Current 页面三个点下方要空一行".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            let before_executor_split = crate::jobs::task::list(&data).len();
            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "三个点上下都应该要一行".into(),
                "fiction-other-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            assert_eq!(
                crate::jobs::task::list(&data).len(),
                before_executor_split + 1
            );

            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "修复登录接口超时并补充重试".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            let mut terminal_target = crate::jobs::task::list(&data)
                .into_iter()
                .find(|record| {
                    record.source.from == "fiction-owner" && record.runner == "fiction-executor"
                })
                .unwrap();
            terminal_target.status = crate::jobs::task::TaskStatus::Done;
            crate::jobs::task::save(&data, &terminal_target).unwrap();
            let before_terminal = crate::jobs::task::list(&data).len();
            inner.start_independent(
                "fiction-owner",
                "fiction-owner",
                "修复登录接口超时".into(),
                "fiction-executor".into(),
                None,
                false,
                crate::jobs::task::AUTO_PRIORITY,
                vec![],
                vec![],
                None,
            );
            assert_eq!(crate::jobs::task::list(&data).len(), before_terminal + 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn progress_query_never_spawns_continue_or_question_recovery() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = task(&mut inner);
            let original = crate::jobs::task::load(&data, &root).unwrap();
            for decision in [
                "",
                r#"{"kind":"task","decision":"continue","task":"继续查询虚构进度"}"#,
                r#"{"kind":"task","decision":"blocked","reason":"需要虚构材料"}"#,
                r#"{"kind":"task","decision":"blocked","blocker_kind":"technical","reason":"tool bridge 超时"}"#,
                r#"{"decision":"done"}"#,
                r#"{"kind":"task","decision":"handoff","to":"fiction-executor","task":"重跑虚构任务"}"#,
                "{",
            ] {
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                let id = inner
                    .assign(
                        "fiction-dialogue",
                        Scope::Room,
                        "fiction-owner",
                        None,
                        "merge-fiction-1 怎么样了".into(),
                        flags,
                    )
                    .unwrap();
                let front = inner.jobs[&id].clone();
                assert!(!front.task && !front.managed && !front.loop_on && front.foreground);
                assert!(front.parent.is_empty());
                let full = if decision.is_empty() {
                    "星砂档案仍在整理。".into()
                } else {
                    format!(
                        "星砂档案仍在整理。\nRUMI_LOOP {}",
                        decision.replace('}', &format!(",\"task_id\":\"{root}\"}}"))
                    )
                };
                // Simulate a runner returning the same bad decision for every automatic job.
                let mut current = Some(id.clone());
                let mut rounds = 0;
                while let Some(next) = current.take().filter(|_| rounds < 16) {
                    rounds += 1;
                    inner.finish_inflight("fiction-dialogue", &next, Phase::Done, full.clone());
                    current = inner
                        .jobs
                        .values()
                        .find(|job| job.runner == "fiction-dialogue")
                        .map(|job| job.id.clone());
                }
                assert_eq!(rounds, 1, "{decision}");
                assert!(current.is_none());
                assert_eq!(inner.jobs.len(), 1);
                assert!(inner.jobs[&root].life == Life::Inflight);
                assert!(inner.reviews.is_empty());
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(id),
                        limit: 1,
                    },
                );
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].phase, "done");
                assert_eq!(rows[0].result, "星砂档案仍在整理。");
                assert!(rows[0].kind.is_empty() && rows[0].parent.is_empty());
                assert!(!rows[0].result.contains("缺少 question"));
                assert_eq!(crate::jobs::task::load(&data, &root).unwrap(), original);
            }
            assert_eq!(crate::jobs::task::list(&data).len(), 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn progress_query_legacy_managed_job_cannot_recover_or_spawn_directly() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = task(&mut inner);
            let mut legacy = inner.jobs[&root].clone();
            legacy.id = nid();
            legacy.runner = "fiction-dialogue".into();
            legacy.host = legacy.runner.clone();
            legacy.goal = format!("{root} 怎么样了");
            legacy.text = crate::agent::job_loop::continuation_task(
                &legacy.goal,
                "补齐 question",
                "虚构旧轮结果",
                &crate::agent::job_loop::Checkpoint::default(),
                2,
            );
            legacy.parent = root.clone();
            crate::jobs::task::on_job(
                &data,
                &crate::jobs::task::JobEvent {
                    id: &legacy.id,
                    parent: &root,
                    from: &legacy.asker,
                    runner: &legacy.runner,
                    phase: "inflight",
                    kind: "managed_task",
                    scope: "room",
                    ..Default::default()
                },
            )
            .unwrap();
            let original = crate::jobs::task::load(&data, &root).unwrap();
            inner.spawn_continue(
                &legacy,
                "补齐 question",
                "虚构回复",
                &crate::agent::job_loop::Checkpoint::default(),
            );
            assert_eq!(inner.jobs.len(), 1);
            inner.settle(
                    legacy,
                    Phase::Done,
                    "星砂档案仍在整理。\nRUMI_LOOP {\"kind\":\"task\",\"decision\":\"blocked\",\"reason\":\"需要虚构材料\"}".into(),
                );
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.reviews.is_empty());
            assert!(inner.jobs[&root].life == Life::Inflight);
            assert_eq!(crate::jobs::task::load(&data, &root).unwrap(), original);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn progress_query_resolves_existing_references_without_resuming_blocked_tasks() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = task(&mut inner);
            let job = inner.jobs.remove(&root).unwrap();
            inner.archive(&job, "blocked", "等待星砂材料");
            for text in [
                format!("{root} 怎么样了"),
                "merge-fiction-1 怎么样了".into(),
                "「整理星砂档案」的进度？".into(),
            ] {
                assert!(inner.is_progress_query("fiction-owner", Scope::Room, &text));
                let mut flags = AskFlags::task(None);
                assert_eq!(
                    inner.resume_context(
                        "fiction-owner",
                        "fiction-executor",
                        text.clone(),
                        &mut flags
                    ),
                    text
                );
                assert!(!flags.task && !flags.managed && flags.parent.is_empty());
            }
            for text in [
                "unknown-fiction-2 怎么样了",
                "merge-fiction-1 怎么样了，继续修复",
                "继续 merge-fiction-1",
                "修复：merge-fiction-1 怎么样了",
            ] {
                assert!(
                    !inner.is_progress_query("fiction-owner", Scope::Room, text),
                    "{text}"
                );
            }
            let mut flags = AskFlags::task(None);
            let update = format!("{root} 材料补齐，继续执行");
            let resumed =
                inner.resume_context("fiction-owner", "fiction-executor", update, &mut flags);
            assert!(flags.task && flags.managed);
            assert_eq!(flags.parent, root);
            assert!(resumed.contains("优先重评这项未完成任务"));
            let mut record = crate::jobs::task::load(&data, &root).unwrap();
            record.scope = "dm".into();
            crate::jobs::task::save(&data, &record).unwrap();
            assert!(inner.is_progress_query(
                "fiction-owner",
                Scope::Dm,
                "merge-fiction-1 怎么样了"
            ));
            assert!(!inner.is_progress_query(
                "fiction-stranger",
                Scope::Dm,
                "merge-fiction-1 怎么样了"
            ));
            assert!(!inner.is_progress_query(
                "fiction-owner",
                Scope::Room,
                "merge-fiction-1 怎么样了"
            ));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
