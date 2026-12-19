//! Tool evidence and structured turn receipt status.

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolEvent {
    pub(super) job_id: String,
    pub(super) action: String,
    pub(super) target: String,
    pub(super) result: String,
    pub(super) ts: u64,
}

fn event_dir(data: &Path) -> PathBuf {
    dir(data).join("event")
}

/// 工具事件（按 job）住在 `event/tool/`，与事件侧车 `event/sidecar/` 分家。
pub(crate) fn tool_event_dir(data: &Path) -> PathBuf {
    event_dir(data).join("tool")
}

pub(crate) fn tool_event_path(data: &Path, job_id: &str) -> PathBuf {
    tool_event_dir(data).join(format!("{job_id}.jsonl"))
}

pub(crate) fn legacy_tool_event_path(data: &Path, job_id: &str) -> PathBuf {
    event_dir(data).join(format!("{job_id}.jsonl"))
}

/// 轮次（无归属卡的对话/前台/定时等执行轮）自己的工具事件目录，住在 `log/t/event/`。
/// 任务事件目录 `log/task/event/tool/` 只放归属任务卡的 job 证据，避免轮次 ID 混进账本。
pub(crate) fn turn_tool_event_dir(data: &Path) -> PathBuf {
    data.join("log/t/event")
}

pub(crate) fn turn_tool_event_path(data: &Path, job_id: &str) -> PathBuf {
    turn_tool_event_dir(data).join(format!("{job_id}.jsonl"))
}

/// 旧平铺工具事件搬进 `tool/`：目标不存在就原子改名；两者并存（混版窗口）
/// 就把旧内容并到新文件前面再移除旧文件。返回是否发生了搬迁。
pub(crate) fn migrate_legacy_tool_event(data: &Path, job_id: &str) -> std::io::Result<bool> {
    let legacy = legacy_tool_event_path(data, job_id);
    if !legacy.exists() {
        return Ok(false);
    }
    let path = tool_event_path(data, job_id);
    std::fs::create_dir_all(tool_event_dir(data))?;
    if !path.exists() {
        std::fs::rename(&legacy, &path)?;
        return Ok(true);
    }
    let mut merged = std::fs::read(&legacy)?;
    merged.extend_from_slice(&std::fs::read(&path)?);
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, merged)?;
    std::fs::rename(&tmp, &path)?;
    if let Err(error) = std::fs::remove_file(&legacy) {
        crate::log_err(data, &format!("旧工具事件移除失败 {job_id}: {error}"));
    }
    Ok(true)
}

pub(super) fn next_event_ts() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = rumi_core::protocol::now_ms();
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

/// 校验并组装一条工具事件；任务与轮次共用同一套字段约束。
fn build_tool_event(
    job_id: &str,
    action: &str,
    target: &str,
    result: &str,
) -> Result<ToolEvent, String> {
    let action = action.trim();
    let target = target.trim();
    let result = result.trim();
    if !safe(job_id)
        || !tool_event_action_valid(action)
        || target.chars().count() > 96
        || target.chars().any(char::is_control)
        || tool_event_result_kind(result).is_none()
    {
        return Err("任务工具事件字段不合法".into());
    }
    Ok(ToolEvent {
        job_id: job_id.to_string(),
        action: action.to_string(),
        target: target.to_string(),
        result: result.to_string(),
        ts: next_event_ts(),
    })
}

fn append_tool_event(path: &Path, event: &ToolEvent) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    serde_json::to_writer(&mut file, event).map_err(std::io::Error::other)?;
    file.write_all(b"\n")
}

pub fn record_tool_event(
    data: &Path,
    job_id: &str,
    action: &str,
    target: &str,
    result: &str,
    runner: &str,
) -> Result<(), String> {
    let event = build_tool_event(job_id, action, target, result)?;
    let path = tool_event_path(data, job_id);
    let write = (|| -> std::io::Result<()> {
        migrate_legacy_tool_event(data, job_id)?;
        append_tool_event(&path, &event)
    })();
    if let Err(error) = write {
        return Err(format!("任务工具事件保存失败 {job_id}: {error}"));
    }
    let Some(id) = owner(data, job_id) else {
        return Ok(());
    };
    let Some(mut rec) = load(data, &id) else {
        return Err(format!("任务工具事件关联记录不存在 {id}"));
    };
    rec.observe_artifact_write(&event);
    let summary = event_summary(&event);
    if rec.events.iter().any(|step| {
        step.job_id == job_id
            && step.title == event_title(&event)
            && step.summary == summary
            && step.started_ms == event.ts
    }) {
        return Ok(());
    }
    settle_running_events(&mut rec.events, event.ts);
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    let success = matches!(
        tool_event_result_kind(&event.result),
        Some(ToolEventResultKind::Success)
    );
    let failed = matches!(
        tool_event_result_kind(&event.result),
        Some(ToolEventResultKind::Failed)
    );
    rec.events.push(TaskStep {
        n,
        title: event_title(&event),
        status: if success {
            StepStatus::Done
        } else if failed {
            StepStatus::Failed
        } else {
            StepStatus::Pending
        },
        agent: runner.to_string(),
        started_ms: event.ts,
        ended_ms: event.ts,
        summary: summary.clone(),
        job_id: job_id.to_string(),
        ..TaskStep::default()
    });
    let note = format!("{} · {summary}", event_title(&event));
    let step = append_step_note(&mut rec, &note);
    rec.updated_ms = event.ts;
    save(data, &rec).map_err(|error| format!("任务事件写入任务记录失败 {id}: {error}"))?;
    append_log(data, &id, "tool_event", step, job_id, &note);
    Ok(())
}

/// 记录一条无归属卡执行轮的工具事件到轮次自己的目录（`log/t/event/`）。
/// 不做任务卡折叠——这类 job 没有卡；读侧 `read_tool_events` 会合并两个目录。
pub fn record_turn_tool_event(
    data: &Path,
    job_id: &str,
    action: &str,
    target: &str,
    result: &str,
) -> Result<(), String> {
    let event = build_tool_event(job_id, action, target, result)?;
    let path = turn_tool_event_path(data, job_id);
    append_tool_event(&path, &event).map_err(|error| format!("轮次工具事件保存失败 {job_id}: {error}"))
}

pub(super) fn event_title(event: &ToolEvent) -> String {
    if event.target.is_empty() {
        event.action.clone()
    } else {
        format!("{} {}", event.action, event.target)
    }
}

pub(super) fn event_summary(event: &ToolEvent) -> String {
    event.result.clone()
}

/// 内核已知的动作词表（启发式进度标签 + 内核工具回执名）。词表外的合法动作
/// 来自适配器结构化展示或工具名本身，补验证据按真实回执采信。
pub(crate) fn tool_event_action_known(action: &str) -> bool {
    matches!(
        action,
        "待办同步"
            | "数据操作"
            | "子代理派发"
            | "子代理状态核对"
            | "子代理协调"
            | "网络取证"
            | "界面检查"
            | "浏览器检查"
            | "测试"
            | "检查/测试"
            | "读取文件"
            | "检索"
            | "修改"
            | "修改文件"
            | "执行"
            | "执行命令"
            | "查询资料"
            | "调用"
            | "工具执行"
            | "执行器"
            | "管理定时"
            | "查询设备"
            | "管理笔记"
            | "到达设备"
            | "管理任务"
            | "写入文件"
            | "检索代码"
    )
}

pub(crate) fn tool_event_action_valid(action: &str) -> bool {
    if action.is_empty() || action.chars().count() > 48 || action.chars().any(char::is_control) {
        return false;
    }
    if tool_event_action_known(action) {
        return true;
    }
    action.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || ch.is_ascii_punctuation()
            || ('\u{4e00}'..='\u{9fff}').contains(&ch)
            || ch == ' '
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolEventResultKind {
    Success,
    Failed,
    Pending,
}

pub(super) fn tool_event_result_kind(result: &str) -> Option<ToolEventResultKind> {
    match result {
        "过" | "过，已截断" | "完成" => Some(ToolEventResultKind::Success),
        "失败" => Some(ToolEventResultKind::Failed),
        "未确认" => Some(ToolEventResultKind::Pending),
        _ => {
            let has_ms = result
                .strip_suffix("）")
                .and_then(|text| text.rsplit_once('（'))
                .and_then(|(_, suffix)| suffix.strip_suffix("ms"))
                .is_some_and(|ms| {
                    ms.strip_prefix("已分页，")
                        .or_else(|| ms.strip_prefix("已截断，"))
                        .unwrap_or(ms)
                        .parse::<u64>()
                        .is_ok()
                });
            if !has_ms {
                return None;
            }
            if result.starts_with("完成（") {
                Some(ToolEventResultKind::Success)
            } else if result.starts_with("失败（") {
                Some(ToolEventResultKind::Failed)
            } else if result.starts_with("未确认（") {
                Some(ToolEventResultKind::Pending)
            } else {
                None
            }
        }
    }
}

pub(crate) fn tool_event_succeeded(result: &str) -> bool {
    tool_event_result_kind(result) == Some(ToolEventResultKind::Success)
}

/// 执行器工具步骤按原始工具名记录后，回执/验收判定仍按它原本对应的动作类别采信。
fn raw_tool_kind(action: &str) -> Option<&'static str> {
    let name = action.to_ascii_lowercase();
    let name = name.rsplit(['/', '.']).next().unwrap_or(&name);
    Some(match name {
        "view" | "read" | "read_file" | "cat" | "open" => "read",
        "grep" | "glob" | "search" | "rg" | "find" | "list_dir" | "ls" => "search",
        "bash" | "shell" | "powershell" | "run" | "exec" => "shell",
        "edit" | "edit_file" | "str_replace" | "apply_patch" | "write" | "create" | "patch" => "write",
        "web_search" | "web_fetch" | "fetch" | "search_web" => "web",
        _ if name.contains("search") || name.contains("grep") || name.contains("glob") => "search",
        _ if name.contains("read") || name.contains("view") => "read",
        _ if name.contains("bash") || name.contains("shell") || name.contains("command") => "shell",
        _ if name.contains("edit")
            || name.contains("write")
            || name.contains("patch")
            || name.contains("create") =>
        {
            "write"
        }
        _ if name.contains("web") || name.contains("fetch") => "web",
        _ => return None,
    })
}

pub(crate) fn raw_tool_is_shell(action: &str) -> bool {
    raw_tool_kind(action) == Some("shell")
}

pub(crate) fn raw_tool_is_write(action: &str) -> bool {
    raw_tool_kind(action) == Some("write")
}

fn raw_tool_is_read(action: &str) -> bool {
    raw_tool_kind(action) == Some("read")
}

impl ToolEvent {
    pub(super) fn succeeded(&self) -> bool {
        tool_event_succeeded(&self.result)
    }

    fn created_task_id(&self) -> Option<&str> {
        if self.action != "管理任务" || !self.succeeded() {
            return None;
        }
        self.target.strip_prefix("create ")
    }

    fn operation(&self) -> &str {
        self.target.split_whitespace().next().unwrap_or_default()
    }

    pub(super) fn is_readback(&self) -> bool {
        matches!(
            (self.action.as_str(), self.operation()),
            ("管理笔记", "get") | ("管理任务" | "管理定时", "show")
        ) || self.action == "读取文件"
            || raw_tool_is_read(&self.action)
    }

    /// 系统记下的写入类动作：文件写入/修改与笔记写入/编辑。
    /// 「全程只读」这类否定性验收据此核对，不要求复核方证明看不到的事。
    pub(super) fn is_write_action(&self) -> bool {
        matches!(self.action.as_str(), "写入文件" | "修改文件")
            || (self.action == "管理笔记"
                && matches!(self.target.split_once(' '), Some(("write" | "edit", name)) if !name.is_empty()))
    }
}

pub(crate) fn tool_history(data: &Path, job_id: &str) -> Vec<String> {
    const MAX_ACTIONS: usize = 12;
    let events = read_tool_events(data, job_id);
    events[events.len().saturating_sub(MAX_ACTIONS)..]
        .iter()
        .map(|event| {
            let operation = event.operation();
            if matches!(event.action.as_str(), "管理任务" | "管理笔记" | "管理定时")
                && matches!(
                    operation,
                    "create" | "write" | "edit" | "update" | "verify" | "get" | "show" | "list"
                )
            {
                format!("{} {operation} → {}", event.action, event.result)
            } else {
                format!("{} → {}", event.action, event.result)
            }
        })
        .collect()
}

pub(crate) fn cron_created_tasks(data: &Path, job_id: &str) -> std::collections::BTreeSet<String> {
    read_tool_events(data, job_id)
        .iter()
        .filter_map(|event| event.created_task_id().map(str::to_owned))
        .collect()
}

pub(crate) fn cron_note_write_receipt(data: &Path, job_id: &str, note: &str) -> bool {
    read_tool_events(data, job_id).iter().any(|event| {
        event.succeeded()
            && event.action == "管理笔记"
            && matches!(event.operation(), "write" | "edit")
            && event.target.split_once(' ').is_some_and(|(_, target)| {
                target.trim().strip_suffix(".md").unwrap_or(target.trim())
                    == note.strip_suffix(".md").unwrap_or(note)
            })
    })
}

/// 本轮核实状态：只认工具事件里的结构化成功回执，不扫模型正文。
pub(crate) fn turn_receipt_status(data: &Path, job_id: &str) -> String {
    let events = read_tool_events(data, job_id);
    let mut parts = Vec::new();
    for event in &events {
        if !event.succeeded() {
            continue;
        }
        let operation = event.operation();
        let label = if matches!(
            event.action.as_str(),
            "管理任务" | "管理笔记" | "管理定时"
        ) && !operation.is_empty()
        {
            format!("{} {operation}", event.action)
        } else {
            event.action.clone()
        };
        if !parts.iter().any(|part| part == &label) {
            parts.push(label);
        }
    }
    if parts.is_empty() {
        "未核实：本轮无成功工具回执".into()
    } else {
        format!("本轮回执：{}", parts.join("；"))
    }
}

/// 面向用户的终态正文不再附核实行。
///
/// 核实仍可经 turn_receipt_status 供内部使用；不要把核对过程写进对话展示。
pub(crate) fn attach_receipt_status(_data: &Path, _job_id: &str, text: &str) -> String {
    text.to_string()
}

/// 从交付/结果正文抽出给人看的短结论：按行截取，不扫语义词表。
pub(crate) fn task_conclusion_text(body: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(1);
    let mut out = String::new();
    let mut lines_kept = 0usize;
    for line in body.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let candidate = if out.is_empty() {
            line.to_string()
        } else {
            format!("{out}\n{line}")
        };
        if candidate.chars().count() > max_chars {
            if out.is_empty() {
                return crate::clip_head(line, max_chars);
            }
            break;
        }
        out = candidate;
        lines_kept += 1;
        if lines_kept >= 4 {
            break;
        }
    }
    out
}

/// 卡上给人看的正文：优先交付回执，否则用 result。
pub(crate) fn preferred_result_body(card: &crate::ledger::task::TaskRecord) -> &str {
    let delivery = card.current_delivery_result().trim();
    if !delivery.is_empty() {
        delivery
    } else {
        card.result.trim()
    }
}

/// 对话里一条卡的结论：短结论 + 任务卡链接。完整交付留在详情。
pub(crate) fn task_chat_conclusion(card: &crate::ledger::task::TaskRecord) -> String {
    let body = preferred_result_body(card);
    let mut conclusion = task_conclusion_text(body, 240);
    if conclusion.is_empty() {
        conclusion = "已完成。".into();
    }
    let title = crate::clip_head(card.title.trim(), 40);
    if title.is_empty() {
        format!("{conclusion}\n详情见任务卡 {}", card.id)
    } else {
        format!("《{title}》\n{conclusion}\n详情见任务卡 {}", card.id)
    }
}

/// 多张卡合流成一次汇报：每张一句结论加链接。
pub(crate) fn task_chat_conclusions(cards: &[crate::ledger::task::TaskRecord]) -> String {
    cards
        .iter()
        .map(task_chat_conclusion)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 回灌通知行用的短结论（折叠摘要也靠它）。
pub(crate) fn task_result_notice(card: &crate::ledger::task::TaskRecord) -> String {
    let body = preferred_result_body(card);
    let conclusion = task_conclusion_text(body, 160);
    if conclusion.is_empty() {
        format!("已完成 · 卡 {}", card.id)
    } else {
        format!("{conclusion} · 卡 {}", card.id)
    }
}

/// result 是否只是 delivery 加上很短的收尾附注（避免详情页同一篇显示两遍）。
pub(crate) fn result_near_duplicate(result: &str, delivery: &str) -> bool {
    let result = result.trim();
    let delivery = delivery.trim();
    if result.is_empty() || delivery.is_empty() {
        return result == delivery;
    }
    if result == delivery {
        return true;
    }
    let (longer, shorter) = if result.len() >= delivery.len() {
        (result, delivery)
    } else {
        (delivery, result)
    };
    if !longer.starts_with(shorter) {
        return false;
    }
    let rest = longer[shorter.len()..].trim();
    if rest.is_empty() {
        return true;
    }
    rest.lines().count() <= 2
        && rest.lines().all(|line| line.chars().count() <= 40)
}

/// 会话转后台的统一口径：不露卡号与建卡仪式，结论回到对话里。
pub(crate) fn session_handoff_reply() -> String {
    "已接手，完成后把结果交到这里。".into()
}

pub(crate) fn chat_task_report(data: &Path, job_id: &str, text: &str) -> Option<String> {
    // 先按账本里的结构化来源关联找本轮建出的卡（source.anchor_job = 本轮回合）。
    let mut created = std::collections::BTreeMap::new();
    for card in matching(data, |record| {
        !record.deleted && !job_id.trim().is_empty() && record.source.anchor_job == job_id
    }) {
        created.insert(card.id.clone(), card);
    }
    // 兼容没有来源标识的旧卡：退回本轮工具回执里记下的建卡记录。
    if created.is_empty() {
        let events = read_tool_events(data, job_id);
        for event in events
            .iter()
            .filter(|event| event.succeeded() && event.action == "管理任务")
        {
            let Some((action, id)) = event.target.split_once(' ') else {
                continue;
            };
            if action == "create" {
                if let Some(card) = load(data, id) {
                    created.insert(card.id.clone(), card);
                }
            }
        }
    }
    // 本轮已真实建卡：有同步交付则合流成结论汇报（短结论 + 卡链接）；
    // 否则保留模型本轮原本回复（不强覆盖「已接手」，避免盖掉同轮已完成的工作）。
    if !created.is_empty() {
        let cards: Vec<_> = created
            .into_values()
            .filter(|card| !preferred_result_body(card).is_empty())
            .collect();
        if !cards.is_empty() {
            return Some(task_chat_conclusions(&cards));
        }
        if text.trim().is_empty() {
            return Some(session_handoff_reply());
        }
        return None;
    }

    None
}

/// 已废弃：完成态不得靠扫正文词表。保留空实现以免旧调用方编译失败；请改用 turn_receipt_status；面向用户的正文不要再附核实行。
pub(crate) fn unsupported_completion(
    _data: &Path,
    _job_id: &str,
    _text: &str,
) -> Option<&'static str> {
    // 不再扫正文词表判完成态；核实改走 turn_receipt_status。
    None
}

/// 让位快照用：按发生顺序取该 job 的工具事件「动作 + 结果」行。
///
/// 交接卡要自带落点（路径、提交号、卡号），这些只在工具事件里有；
/// 不调模型写摘要，避免摘要本身再占一次对话 lane。
#[cfg(test)]
pub fn tool_event_lines(data: &Path, job_id: &str) -> Vec<String> {
    read_tool_events(data, job_id)
        .into_iter()
        .map(|event| {
            let title = event_title(&event);
            let result = event.result.trim();
            if result.is_empty() {
                title
            } else {
                format!("{title} → {result}")
            }
        })
        .collect()
}

pub(super) fn read_tool_events(data: &Path, job_id: &str) -> Vec<ToolEvent> {
    if !safe(job_id) {
        return Vec::new();
    }
    let mut events = read_task_tool_events(data, job_id);
    let turn = parse_tool_event_file(data, job_id, &turn_tool_event_path(data, job_id));
    if !turn.is_empty() {
        if events.is_empty() {
            return turn;
        }
        // 同一 job 可能先以轮次身份落事件、建卡后再落任务事件；按时间合并。
        events.extend(turn);
        events.sort_by_key(|event| event.ts);
    }
    events
}

/// 任务事件目录（含旧平铺兼容位置）里该 job 的事件。
fn read_task_tool_events(data: &Path, job_id: &str) -> Vec<ToolEvent> {
    let path = tool_event_path(data, job_id);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // 兼容尚未搬迁的旧平铺位置。
            match std::fs::read_to_string(legacy_tool_event_path(data, job_id)) {
                Ok(contents) => contents,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
                Err(error) => {
                    crate::log_err(data, &format!("任务工具事件读取失败 {job_id}: {error}"));
                    return Vec::new();
                }
            }
        }
        Err(error) => {
            crate::log_err(data, &format!("任务工具事件读取失败 {job_id}: {error}"));
            return Vec::new();
        }
    };
    parse_tool_event_lines(data, job_id, &contents)
}

fn parse_tool_event_file(data: &Path, job_id: &str, path: &Path) -> Vec<ToolEvent> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_tool_event_lines(data, job_id, &contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            crate::log_err(data, &format!("轮次工具事件读取失败 {job_id}: {error}"));
            Vec::new()
        }
    }
}

fn parse_tool_event_lines(data: &Path, job_id: &str, contents: &str) -> Vec<ToolEvent> {
    contents
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match serde_json::from_str(line) {
            Ok(event) => Some(event),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("任务工具事件格式错误 {job_id}:{}: {error}", index + 1),
                );
                None
            }
        })
        .collect()
}
