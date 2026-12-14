//! Task snapshots, indexes and sidecar persistence.

use super::*;
use crate::ledger;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use tokio::sync::watch;

pub(super) fn dir(data: &Path) -> PathBuf {
    data.join("log/task")
}

pub(crate) fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

pub(crate) fn cron_input(data: &Path, id: &str) -> Result<TaskRecord, String> {
    if !safe(id) {
        return Err(format!("任务编号不合法：{id}"));
    }
    let bytes = std::fs::read(dir(data).join(format!("{id}.json")))
        .map_err(|error| format!("读取任务 {id}：{error}"))?;
    let record: TaskRecord =
        serde_json::from_slice(&bytes).map_err(|error| format!("解析任务 {id}：{error}"))?;
    if record.id != id {
        return Err(format!("任务快照编号与 {id} 不一致"));
    }
    Ok(record)
}

fn snapshot_lock(data: &Path, id: &str) -> std::io::Result<std::fs::File> {
    if !safe(id) {
        return Err(std::io::Error::other("任务 id 不合法"));
    }
    let dir = dir(data);
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{id}.lock")))?;
    lock.lock()?;
    Ok(lock)
}

pub fn save(data: &Path, rec: &TaskRecord) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, &rec.id)?;
    let mut rec = rec.clone();
    if let Some(previous) =
        ledger::cache::fresh_record(data, &rec.id).unwrap_or_else(|| load_disk(data, &rec.id))
    {
        // A stale hub snapshot must not undo a CLI correction or completed model filing.
        rec.filing = previous.filing;
        rec.aide_execution_session = previous.aide_execution_session;
        let incoming = std::mem::replace(&mut rec.aide_sessions, previous.aide_sessions);
        for session in incoming {
            if !rec
                .aide_sessions
                .iter()
                .any(|current| current.session_id == session.session_id)
            {
                rec.aide_sessions.push(session);
            }
        }
        let incoming_links = std::mem::take(&mut rec.external_links);
        rec.external_links = previous.external_links;
        for link in incoming_links {
            maybe_push_external_link(&mut rec.external_links, link);
        }
    }
    save_snapshot(data, rec)
}

pub(crate) fn note_receipt_review(
    data: &Path,
    task: &str,
    receipt: &rumi_core::protocol::TaskReceiptRef,
    note: &str,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, task)?;
    let Some(mut record) =
        ledger::cache::fresh_record(data, task).unwrap_or_else(|| load_disk(data, task))
    else {
        return Ok(());
    };
    if record.status != TaskStatus::Blocked
        || record.deleted
        || !record.archived.is_empty()
        || record.confirmation.is_some()
        || !record.awaiting_receipt_review()
        || record.receipt_ref().as_ref() != Some(receipt)
    {
        return Ok(());
    }
    let details = format!("{note}\n{}", record.verification_gap_summary());
    record.result = ledger::task_fold::with_note(&record.result, &details);
    record.updated_ms = rumi_core::protocol::now_ms();
    save_snapshot(data, record)
}

pub(crate) fn bind_aide(
    data: &Path,
    id: &str,
    sessions: &[crate::integrations::aide::AideSession],
) -> std::io::Result<()> {
    let workflow = aide_workflow(data, id)?;
    let mut records =
        std::collections::BTreeMap::<String, Vec<&crate::integrations::aide::AideSession>>::new();
    for session in sessions {
        if session.session_id.trim().is_empty() || session.session_id.chars().any(char::is_control)
        {
            return Err(std::io::Error::other("AIDE 会话 id 不能为空"));
        }
        let owner = aide_owner(data, &session.session_id)?;
        if owner
            .as_ref()
            .is_some_and(|owner| !workflow.iter().any(|record| &record.id == owner))
        {
            return Err(std::io::Error::other(
                "AIDE 会话已属于其他任务工作流，不能跨任务绑定",
            ));
        }
        let owner = owner.unwrap_or_else(|| id.to_string());
        records.entry(id.into()).or_default().push(session);
        if owner != id {
            records.entry(owner).or_default().push(session);
        }
    }
    for (target, sessions) in records {
        let _lock = snapshot_lock(data, &target)?;
        let mut current = ledger::cache::fresh_record(data, &target)
            .unwrap_or_else(|| load_disk(data, &target))
            .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{target}")))?;
        for session in sessions {
            crate::integrations::aide::task_session::merge(
                &mut current.aide_sessions,
                session.clone(),
            );
        }
        save_snapshot(data, current)?;
    }
    Ok(())
}

pub(crate) fn bind_aide_execution(data: &Path, id: &str, session_id: &str) -> std::io::Result<()> {
    if session_id.is_empty()
        || session_id.contains(|ch: char| ch.is_whitespace() || ch.is_control())
        || session_id.contains("://")
    {
        return Err(std::io::Error::other("AIDE 执行会话 ID 不合法"));
    }
    let _lock = snapshot_lock(data, id)?;
    let mut record = ledger::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    if aide_owner(data, session_id)?.is_some_and(|owner| owner != id) {
        return Err(std::io::Error::other("AIDE 执行会话已属于其他任务"));
    }
    record.aide_execution_session = session_id.into();
    crate::integrations::aide::task_session::merge(
        &mut record.aide_sessions,
        crate::integrations::aide::AideSession {
            session_id: session_id.into(),
            conclusion: String::new(),
            document_paths: Vec::new(),
        },
    );
    maybe_push_external_link(
        &mut record.external_links,
        rumi_core::protocol::TaskExternalLink {
            kind: "aide".into(),
            r#ref: session_id.into(),
            open: format!("rumi aide show {session_id} --since 0"),
            label: "AIDE 会话".into(),
        },
    );
    save_snapshot(data, record)
}

pub(crate) fn runs_on_aide(record: &TaskRecord) -> bool {
    record.dispatch_spec.as_ref().and_then(|spec| spec.executor)
        == Some(rumi_core::protocol::TaskExecutor::LegacySession)
}

fn aide_workflow(data: &Path, task: &str) -> std::io::Result<Vec<TaskRecord>> {
    let mut records = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut current = task.to_string();
    while !current.is_empty() {
        if !seen.insert(current.clone()) {
            return Err(std::io::Error::other("AIDE 工作流 parent_task 存在循环"));
        }
        let record = load(data, &current)
            .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{current}")))?;
        current = record.parent_task.clone();
        records.push(record);
    }
    Ok(records)
}

/// 若该 AIDE 会话已挂到某个任务，返回任务 id。
pub(crate) fn aide_bound_task(data: &Path, session_id: &str) -> Result<Option<String>, String> {
    aide_owner(data, session_id).map_err(|error| error.to_string())
}

fn aide_owner(data: &Path, session_id: &str) -> std::io::Result<Option<String>> {
    let records: Vec<_> = list(data)
        .into_iter()
        .filter(|record| {
            record
                .aide_sessions
                .iter()
                .any(|session| session.session_id == session_id)
        })
        .collect();
    if records.is_empty() {
        return Ok(None);
    }
    let mut owners = Vec::new();
    for candidate in &records {
        let mut depth = None;
        let mut owns_all = true;
        for record in &records {
            let workflow = aide_workflow(data, &record.id)?;
            if !workflow.iter().any(|ancestor| ancestor.id == candidate.id) {
                owns_all = false;
                break;
            }
            if record.id == candidate.id {
                depth = Some(workflow.len());
            }
        }
        if owns_all {
            owners.push((depth.unwrap_or(usize::MAX), candidate.id.clone()));
        }
    }
    owners.sort_by_key(|(depth, _)| *depth);
    owners
        .into_iter()
        .next()
        .map(|(_, owner)| Some(owner))
        .ok_or_else(|| std::io::Error::other("AIDE 会话存在冲突或无归属历史"))
}

pub(crate) fn add_external_link(
    data: &Path,
    id: &str,
    link: rumi_core::protocol::TaskExternalLink,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, id)?;
    let mut rec = ledger::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    maybe_push_external_link(&mut rec.external_links, link);
    save_snapshot(data, rec)
}

/// 卡面提示：结论来自会话，前因看链接。不搬对话原文，只多这一句。
pub(crate) const SESSION_ORIGIN_NOTE: &str = "本卡结论来自会话，前因见链接";

/// 「正文短」的上限：过了这个字数，卡面自己交代了事情，不再补链接。
const CONTEXT_MAX_CHARS: usize = 48;

/// 指代词：卡面只有一句结论时，前因都落在这些词后面。
const CONTEXT_PRONOUNS: [&str; 14] = [
    "这个",
    "那个",
    "这件",
    "那件",
    "这条",
    "那条",
    "这句",
    "那句",
    "上面",
    "刚才",
    "前面",
    "上一条",
    "照旧",
    "按这个",
];

/// 自述背景的标记：卡面已经写了缘起或验收，就不算缺上下文。
const CONTEXT_BACKGROUND: [&str; 8] = [
    "背景",
    "原因",
    "缘起",
    "验收",
    "落点",
    "路径",
    "目标",
    "问题：",
];

/// 改派前判定：卡面正文是不是只有一句靠对话解释的结论。
///
/// 只认三条同时成立：正文短（单段、不超过 [`CONTEXT_MAX_CHARS`] 字）、含指代词、
/// 没写背景。缺一条都不补——宁可让接手方追问，也不拿猜测改写任务正文。
pub(crate) fn context_driven_goal(goal: &str) -> bool {
    let text = goal.trim();
    if text.is_empty() || text.chars().count() > CONTEXT_MAX_CHARS {
        return false;
    }
    if text.lines().filter(|line| !line.trim().is_empty()).count() > 1 {
        return false;
    }
    if CONTEXT_BACKGROUND.iter().any(|mark| text.contains(mark)) {
        return false;
    }
    CONTEXT_PRONOUNS.iter().any(|mark| text.contains(mark))
}

/// 上下文驱动的卡：把卡上已绑定的当前会话挂成链接，卡面补一句提示。
///
/// 返回挂上的 session_id；卡面信息充实、卡上没有会话、或已经补过时返回 `None`。
/// 只写链接与一句话，不写入对话原文，也不改写任务本身的要求。
pub(crate) fn attach_session_origin(rec: &mut TaskRecord) -> Option<String> {
    if rec.goal.contains(SESSION_ORIGIN_NOTE) || !context_driven_goal(&rec.goal) {
        return None;
    }
    let session = rec
        .aide_sessions
        .iter()
        .rev()
        .map(|session| session.session_id.trim())
        .find(|id| !id.is_empty())?
        .to_string();
    maybe_push_external_link(
        &mut rec.external_links,
        rumi_core::protocol::TaskExternalLink {
            kind: "aide".into(),
            r#ref: session.clone(),
            open: format!("rumi aide show {session} --since 0"),
            label: "AIDE 会话".into(),
        },
    );
    rec.goal = format!("{}\n\n{}", rec.goal.trim_end(), SESSION_ORIGIN_NOTE);
    Some(session)
}

/// 笔记改名/合并后同步任务卡上的 `kind=note` 链接，免得旧名留在卡上变成死链。
///
/// 只换指向旧名的项：`ref` 保留原来的 `.md` 写法，`label` 里出现的旧名一并替换。
/// 返回被改动的卡片数；读不到或写不进的任务跳过，不打断改名本身。
pub(crate) fn rewrite_note_links(data: &Path, old: &str, new: &str) -> usize {
    if old == new || old.trim().is_empty() || new.trim().is_empty() {
        return 0;
    }
    let mut touched = 0;
    for mut rec in all_disk(data) {
        let mut changed = false;
        for link in &mut rec.external_links {
            if link.kind != "note" || note_stem(&link.r#ref) != old {
                continue;
            }
            let with_md = link.r#ref.trim_end().ends_with(".md");
            link.r#ref = if with_md {
                format!("{new}.md")
            } else {
                new.to_string()
            };
            if link.label.contains(old) {
                link.label = link.label.replace(old, new);
            }
            changed = true;
        }
        if !changed {
            continue;
        }
        rec.updated_ms = rumi_core::protocol::now_ms();
        if save_snapshot(data, rec).is_ok() {
            touched += 1;
        }
    }
    touched
}

/// 单张任务卡落盘上限。超出后把最早的整条事件挪到侧车文件，卡本身降回上限内。
const CARD_LIMIT_BYTES: usize = 48 * 1024;
/// 窗口里至少留这么多条，避免一条超长事件把窗口清空、看不出最近在干什么。
const EVENTS_MIN_KEEP: usize = 3;

fn event_sidecar(data: &Path, id: &str) -> PathBuf {
    dir(data).join("event").join(format!("{id}.json"))
}

fn pretty_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec_pretty(value).map_or(0, |bytes| bytes.len())
}

/// 卡内窗口装满后，把最早的整条事件挪到侧车文件。
///
/// 只移动不删：`events_archived` 记已移出条数，`archived_events` 原样读回，
/// 展示层读的时候拼回去，看到的事件流和压缩前一致。
/// 侧车写失败就保持原样——宁可卡片大一点，也不能凭空少事件。
fn spill_events(data: &Path, rec: &mut TaskRecord) {
    if rec.events.len() <= EVENTS_MIN_KEEP {
        return;
    }
    let total = pretty_len(rec);
    if total <= CARD_LIMIT_BYTES {
        return;
    }
    // 单条事件的落盘宽度：事件在 pretty 里每行缩进两格。
    let widths: Vec<usize> = rec
        .events
        .iter()
        .map(|event| pretty_len(event) + 16)
        .collect();
    let events_bytes: usize = widths.iter().sum();
    let body = total.saturating_sub(events_bytes);
    let budget = CARD_LIMIT_BYTES.saturating_sub(body + 512);
    let mut size = 0usize;
    let mut start = rec.events.len();
    for index in (0..rec.events.len()).rev() {
        let keeps_enough = rec.events.len() - index <= EVENTS_MIN_KEEP;
        if size + widths[index] > budget && !keeps_enough {
            break;
        }
        size += widths[index];
        start = index;
    }
    if start == 0 {
        return;
    }
    let mut spilled: Vec<TaskStep> = rec.events[..start].to_vec();
    // 移出去的就不在卡里了，别让侧车留一条永远 running 的记录。
    for event in &mut spilled {
        if event.status == StepStatus::Running {
            event.status = StepStatus::Done;
            if event.ended_ms == 0 {
                event.ended_ms = event.started_ms;
            }
        }
    }
    let count = spilled.len() as u32;
    if write_sidecar(data, &rec.id, &spilled).is_err() {
        return;
    }
    rec.events.drain(..start);
    rec.events_archived = rec.events_archived.saturating_add(count);
}

fn read_sidecar(data: &Path, id: &str) -> Vec<TaskStep> {
    std::fs::read(event_sidecar(data, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<TaskStep>>(&bytes).ok())
        .unwrap_or_default()
}

fn write_sidecar(data: &Path, id: &str, fresh: &[TaskStep]) -> std::io::Result<()> {
    let path = event_sidecar(data, id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut all = read_sidecar(data, id);
    all.extend(fresh.iter().cloned());
    let bytes = serde_json::to_vec(&all).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 侧车里已移出的早期事件（按原顺序），接在卡内窗口之前。
pub fn archived_events(data: &Path, id: &str) -> Vec<TaskStep> {
    if !safe(id) {
        return Vec::new();
    }
    read_sidecar(data, id)
}

fn note_stem(name: &str) -> &str {
    let trimmed = name.trim();
    trimmed.strip_suffix(".md").unwrap_or(trimmed)
}

fn save_snapshot(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
    let (prior_filing, prior_dispatch) = ledger::cache::fresh_record(data, &rec.id)
        .unwrap_or_else(|| load_disk(data, &rec.id))
        .map_or((None, None), |prior| {
            (prior.filing, Some((prior.status, prior.dispatch_id)))
        });
    ledger::filing::prepare(data, &mut rec);
    if rec.filing != prior_filing {
        if let Some(filing) = &rec.filing {
            ledger::filing::append(data, &rec.id, filing)?;
        }
    }
    crate::integrations::aide::task_session::checkpoint(
        &mut rec.checkpoint.evidence,
        &rec.aide_sessions,
    );
    ledger::step_summary::normalize_steps(&mut rec.steps);
    spill_events(data, &mut rec);
    sync_auto_archive(&mut rec);
    let bytes = serde_json::to_vec_pretty(&rec).map_err(std::io::Error::other)?;
    let dir = dir(data);
    let tmp = dir.join(format!("{}.json.tmp", rec.id));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{}.json", rec.id)))?;
    let wake = prior_dispatch
        .as_ref()
        .is_none_or(|(status, dispatch)| *status != rec.status || *dispatch != rec.dispatch_id)
        .then(|| rec.id.clone());
    crate::notify::saved(data, &rec, prior_dispatch.map(|(status, _)| status));
    ledger::cache::saved(data, rec);
    if let Some(id) = wake {
        notify_watchers(data, &id);
    }
    Ok(())
}

pub(crate) fn snapshot_stamp(data: &Path, id: &str) -> Option<ledger::cache::Stamp> {
    if safe(id) {
        ledger::cache::stamp(&dir(data).join(format!("{id}.json")))
            .filter(|(_, time)| time.is_some())
    } else {
        None
    }
}

pub fn load(data: &Path, id: &str) -> Option<TaskRecord> {
    inspect(data, id, TaskRecord::clone)
}

pub(super) fn inspect<T>(data: &Path, id: &str, project: impl Fn(&TaskRecord) -> T) -> Option<T> {
    if !safe(id) {
        return None;
    }
    if let Some(record) = ledger::cache::with(data, |state| state.records.get(id).map(&project)) {
        return record;
    }
    load_disk(data, id).as_ref().map(project)
}

pub(crate) fn load_current(data: &Path, id: &str) -> Option<TaskRecord> {
    if safe(id) {
        ledger::cache::fresh_record(data, id).unwrap_or_else(|| load_disk(data, id))
    } else {
        None
    }
}

pub(in crate::ledger) fn load_disk(data: &Path, id: &str) -> Option<TaskRecord> {
    let bytes = std::fs::read(dir(data).join(format!("{id}.json"))).ok()?;
    match serde_json::from_slice::<TaskRecord>(&bytes) {
        Ok(mut rec) => {
            ledger::step_summary::normalize_steps(&mut rec.steps);
            Some(rec)
        }
        Err(error) => {
            crate::log_err(data, &format!("任务记录损坏 {id}: {error}"));
            None
        }
    }
}

fn by_recent_update(a: &TaskRecord, b: &TaskRecord) -> std::cmp::Ordering {
    b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id))
}

pub(in crate::ledger) fn snapshots(data: &Path) -> Vec<TaskRecord> {
    matching(data, |record| !record.deleted)
}

/// Newest updates first, with task IDs ascending for ties.
/// The predicate runs under the ledger cache lock: inspect fields only, no ledger calls.
pub(crate) fn matching(data: &Path, predicate: impl Fn(&TaskRecord) -> bool) -> Vec<TaskRecord> {
    if let Some(mut records) = ledger::cache::with(data, |state| {
        state
            .records
            .values()
            .filter(|record| predicate(record))
            .cloned()
            .collect::<Vec<_>>()
    }) {
        records.sort_by(by_recent_update);
        return records;
    }
    all_disk(data).into_iter().filter(predicate).collect()
}

/// Card IDs for artifact cleanup and job-log IDs (including the card roots).
pub(crate) fn retention_ids(data: &Path) -> (HashSet<String>, HashSet<String>) {
    let mut tasks = HashSet::new();
    let mut jobs = HashSet::new();
    let mut retain = |record: &TaskRecord| {
        if !record.deleted && !record.archive_moved() {
            tasks.insert(record.id.clone());
            jobs.insert(record.id.clone());
            jobs.extend(record.jobs.iter().cloned());
        }
    };
    if ledger::cache::with(data, |state| state.records.values().for_each(&mut retain)).is_none() {
        all_disk(data).iter().for_each(retain);
    }
    (tasks, jobs)
}

pub(super) fn all(data: &Path) -> Vec<TaskRecord> {
    matching(data, |_| true)
}

pub(in crate::ledger) fn all_disk(data: &Path) -> Vec<TaskRecord> {
    let Ok(entries) = std::fs::read_dir(dir(data)) else {
        return Vec::new();
    };
    let mut out: Vec<TaskRecord> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            safe(id).then(|| load_disk(data, id)).flatten()
        })
        .collect();
    out.sort_by(by_recent_update);
    out
}

#[derive(Serialize)]
struct LogLine<'a> {
    ts: u64,
    event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    step: Option<u32>,
    job_id: &'a str,
    note: &'a str,
}

pub fn append_log(data: &Path, id: &str, event: &str, step: Option<u32>, job_id: &str, note: &str) {
    if !safe(id) {
        return;
    }
    let dir = dir(data);
    let _ = std::fs::create_dir_all(&dir);
    let line = LogLine {
        ts: rumi_core::protocol::now_ms(),
        event,
        step,
        job_id,
        note,
    };
    let Ok(mut text) = serde_json::to_string(&line) else {
        return;
    };
    text.push('\n');
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{id}.log")))
    {
        let _ = file.write_all(text.as_bytes());
    }
}

/// 计划没写进任务卡时留一条记录，别让失败静默。
pub fn reject_plan(data: &Path, job_id: &str, host: &str, reason: &str) {
    match owner(data, job_id) {
        Some(id) => append_log(
            data,
            &id,
            "plan_rejected",
            None,
            job_id,
            &format!("计划未写入：{reason}（host={host}）"),
        ),
        None => {
            let _ = crate::log_err(
                data,
                &format!("计划未写入且无可归属任务卡：{reason}（job={job_id} host={host}）"),
            );
        }
    }
}

/// 读过程记录原文行（测试和回溯用）。
pub fn read_log(data: &Path, id: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir(data).join(format!("{id}.log")))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn owner(data: &Path, job_id: &str) -> Option<String> {
    if !safe(job_id) {
        return None;
    }
    if let Some(owner) = ledger::cache::with(data, |state| state.owners.get(job_id).cloned()) {
        return owner;
    }
    let id = std::fs::read_to_string(dir(data).join("job").join(job_id)).ok()?;
    let id = id.trim();
    safe(id).then(|| id.to_string())
}

pub(super) fn link(data: &Path, job_id: &str, task_id: &str) {
    if !safe(job_id) {
        return;
    }
    let jdir = dir(data).join("job");
    let _ = std::fs::create_dir_all(&jdir);
    match std::fs::write(jdir.join(job_id), task_id) {
        Ok(()) => ledger::cache::linked(data, job_id, task_id),
        Err(error) => {
            crate::log_err(data, &format!("任务归属保存失败 {job_id}: {error}"));
        }
    }
}

struct WatchEntry {
    sender: watch::Sender<()>,
    waiters: usize,
}

type WatchRegistry = HashMap<PathBuf, HashMap<String, WatchEntry>>;
static WAITERS: OnceLock<Mutex<WatchRegistry>> = OnceLock::new();

pub(crate) struct TaskChanges {
    data: PathBuf,
    id: String,
    receiver: watch::Receiver<()>,
}

impl TaskChanges {
    pub(crate) fn subscribe(data: &Path, id: &str) -> Self {
        let mut registry = WAITERS.get_or_init(Mutex::default).lock().unwrap();
        let entry = registry
            .entry(data.to_owned())
            .or_default()
            .entry(id.to_owned())
            .or_insert_with(|| WatchEntry {
                sender: watch::Sender::new(()),
                waiters: 0,
            });
        entry.waiters += 1;
        Self {
            data: data.to_owned(),
            id: id.to_owned(),
            receiver: entry.sender.subscribe(),
        }
    }

    pub(crate) async fn changed(&mut self) {
        self.receiver
            .changed()
            .await
            .expect("task watcher retains its sender");
    }
}

impl Drop for TaskChanges {
    fn drop(&mut self) {
        let mut registry = WAITERS.get().unwrap().lock().unwrap();
        let tasks = registry.get_mut(&self.data).unwrap();
        let entry = tasks.get_mut(&self.id).unwrap();
        entry.waiters -= 1;
        if entry.waiters == 0 {
            tasks.remove(&self.id);
        }
        if tasks.is_empty() {
            registry.remove(&self.data);
        }
    }
}

fn notify_watchers(data: &Path, id: &str) {
    let Some(registry) = WAITERS.get() else {
        return;
    };
    let registry = registry.lock().unwrap();
    if let Some(entry) = registry.get(data).and_then(|tasks| tasks.get(id)) {
        entry.sender.send_replace(());
    }
}
