//! Tool evidence and completion-claim checks.

use std::{borrow::Cow, ops::ControlFlow};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use super::*;
use crate::ledger;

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

fn raw_tool_is_check(action: &str) -> bool {
    matches!(raw_tool_kind(action), Some("shell" | "search" | "web"))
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

pub(crate) fn check_not_executed(
    data: &Path,
    card: &TaskRecord,
    job_id: &str,
) -> Result<(), &'static str> {
    if card.has_current_delivery()
        || card.artifact_write.is_some()
        || !card.pending.is_empty()
        || ledger::control::pending_confirmation(card).is_some()
    {
        return Err("卡上已有交付、写入或待办，不能按未执行结案");
    }
    let events = read_tool_events(data, job_id);
    if events.iter().any(|event| {
        matches!(
            (event.action.as_str(), event.operation()),
            ("写入文件" | "修改文件" | "修改" | "删除文件", _)
                | ("管理笔记", "write" | "edit" | "rename" | "merge" | "delete")
        ) || raw_tool_is_write(&event.action)
    }) {
        return Err("本轮记录到写操作，不能按未执行结案");
    }
    if !events.iter().any(|event| {
        event.succeeded()
            && (event.is_readback()
                || matches!(
                    event.action.as_str(),
                    "检索" | "检索代码" | "查询资料" | "执行" | "执行命令" | "检查/测试"
                )
                || (event.action == "管理笔记" && event.operation() == "list")
                || raw_tool_is_check(&event.action))
    }) {
        return Err("未执行回执缺少本轮成功的前置核对工具记录");
    }
    Ok(())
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

fn walk_completion_clauses(
    text: &str,
    separators: &[char],
    mut visit: impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut fenced = false;
    let mut snapshot_report = false;
    let mut historical_section = false;
    let text = without_example_cells(text);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.starts_with('>') || line.is_empty() {
            continue;
        }
        let line = without_quoted_text(line);
        let heading = claim_heading(&line);
        if let Some(heading) = heading {
            historical_section =
                snapshot_report && heading.contains("会话") && heading.contains("进展");
        }
        // 只把明确来自快照的进展条目当转述，不豁免整段回复。
        let historical_bullet =
            historical_section && (line.starts_with("- ") || line.starts_with("* "));
        if !historical_bullet && heading.is_none() {
            historical_section = false;
        }
        snapshot_report |= line.contains("会话快照") && line.contains("不是实时");
        for sentence in line
            .split_inclusive(['。', '；', ';'])
            .filter(|sentence| !historical_statement(sentence, historical_bullet))
        {
            for clause in sentence.split(separators) {
                visit(clause)?;
            }
        }
    }
    ControlFlow::Continue(())
}

pub(crate) fn session_handoff_reply(ids: &str) -> String {
    format!("已建卡：{ids}。后续看任务通知。")
}

pub(crate) fn chat_task_report_without_events(text: &str) -> Option<String> {
    claims_chat_task_action(text)
        .then(|| "任务回执：本轮没有可核对的建卡或查卡回执，无法确认所称派单或执行状态。".into())
}

pub(crate) fn chat_task_report(data: &Path, job_id: &str, text: &str) -> Option<String> {
    let events = read_tool_events(data, job_id);
    let mut created = std::collections::BTreeMap::new();
    let mut checked = std::collections::BTreeMap::new();
    for event in events
        .iter()
        .filter(|event| event.succeeded() && event.action == "管理任务")
    {
        let Some((action, id)) = event.target.split_once(' ') else {
            continue;
        };
        match action {
            "create" => {
                if let Some(card) = load(data, id) {
                    created.insert(card.id.clone(), card);
                }
            }
            "show" | "wait" => {
                if let Some(card) =
                    load(data, id).or_else(|| owner(data, id).and_then(|id| load(data, &id)))
                {
                    checked.insert(card.id, card.status);
                }
            }
            _ => {}
        }
    }
    let states = |cards: std::collections::BTreeMap<String, TaskStatus>| {
        cards
            .into_iter()
            .map(|(id, status)| format!("{id}（{}）", status.as_str()))
            .collect::<Vec<_>>()
            .join("、")
    };
    if !created.is_empty() {
        let current = created
            .iter()
            .map(|(id, card)| (id.clone(), card.status))
            .collect();
        let mut report = format!(
            "任务回执：本轮建卡 {}。括号内为账本状态；建卡不代表执行器已接单。",
            states(current)
        );
        for (id, card) in created {
            let result = card.current_delivery_result();
            if !result.is_empty() {
                let preview = crate::clip_head(result, 1_000);
                report.push_str(&format!(
                    "\n\n{id} 的执行器回执（不等于验收）：\n{}",
                    preview
                ));
                if preview != result {
                    report.push_str("\n（预览；全文可在任务卡的 delivery_result 续读。）");
                }
            }
        }
        return Some(report);
    }

    if checked.is_empty() {
        return chat_task_report_without_events(text);
    }
    claims_chat_task_action(text).then(|| {
        format!(
            "任务回执：账本显示 {}；本轮未确认新建或重新派发。",
            states(checked)
        )
    })
}

fn claims_chat_task_action(text: &str) -> bool {
    walk_completion_clauses(text, &['。', '；', '，', ';', ',', '—'], |clause| {
        if chat_task_claim(clause) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn normalize_claim_clause(clause: &str) -> Cow<'_, str> {
    let clause = if clause.contains('*') {
        Cow::Owned(clause.replace('*', ""))
    } else {
        Cow::Borrowed(clause)
    };
    if clause.contains("已经") {
        Cow::Owned(clause.replace("已经", "已"))
    } else {
        clause
    }
}

fn chat_task_claim(clause: &str) -> bool {
    let clause = normalize_claim_clause(clause);
    if clause.contains(['?', '？']) {
        return false;
    }
    let statement = clause.trim_start_matches([' ', '-', '•']);
    let statement = ["本轮", "这轮", "本次", "刚刚"]
        .into_iter()
        .find_map(|prefix| statement.strip_prefix(prefix))
        .unwrap_or(statement)
        .trim_start();
    let statement = ["我们", "我"]
        .into_iter()
        .find_map(|prefix| {
            statement
                .strip_prefix(prefix)
                .map(str::trim_start)
                .filter(|tail| tail.starts_with('已'))
        })
        .unwrap_or(statement);
    let dispatched = ["已派", "任务已派", "卡已派", "派单成功"]
        .iter()
        .any(|prefix| statement.starts_with(prefix));
    let created = [
        "已建卡",
        "已建好卡",
        "已为你建卡",
        "建卡成功",
        "卡已建",
        "任务卡已建",
        "已创建任务卡",
        "已创建卡片",
        "已新建任务卡",
    ]
    .iter()
    .any(|prefix| {
        statement
            .strip_prefix(prefix)
            .is_some_and(|tail| !tail.trim_start().starts_with('的'))
    });
    let running = [
        "实施已在跑",
        "执行已在跑",
        "任务已开始执行",
        "执行器已接单",
        "当前 running",
        "状态：running",
    ]
    .iter()
    .any(|phrase| statement.starts_with(phrase));
    created || dispatched || running
}

pub(crate) fn unsupported_completion(
    data: &Path,
    job_id: &str,
    text: &str,
) -> Option<&'static str> {
    let mut claims = Vec::new();
    let _ = walk_completion_clauses(text, &['。', '；', '，', ';', ','], |clause| {
        let clause = normalize_claim_clause(clause);
        let has = |phrases: &[&str]| phrases.iter().any(|phrase| clause.contains(phrase));
        let created = has(&[
            "已创建",
            "已建立",
            "已新建",
            "已建 ",
            "创建成功",
            "新建成功",
        ]);
        let wrote = has(&["已写", "已落盘", "已更新", "写入成功", "保存成功"]);
        if has(&["已建卡", "建卡成功", "任务卡已建"]) || created && has(&["任务卡", "卡片"])
        {
            claims.push(("建卡", "管理任务", &["create"][..]));
        }
        if (created || wrote || has(&["笔记已保存"])) && has(&["笔记"]) {
            claims.push(("写笔记", "管理笔记", &["write", "edit"][..]));
        }
        if (created || wrote || has(&["定时已建", "定时已配", "已设好", "已设置"]))
            && has(&["定时", "cron", "Cron"])
        {
            claims.push(("设置定时", "管理定时", &["create", "update", "builtin"][..]));
        }
        let bare_write = clause
            .trim_start_matches([' ', '-', '•'])
            .strip_prefix("已写")
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '：', ':']));
        if (has(&[
            "已写入",
            "已写好",
            "已写完",
            "已写文件",
            "已落盘",
            "写入成功",
        ]) || bare_write)
            && !has(&["笔记", "定时", "cron", "Cron"])
        {
            claims.push(("写入", "写入文件", &[][..]));
        }
        if has(&["回读命中", "已回读", "回读成功"]) {
            claims.push(("回读", "", &[][..]));
        }
        ControlFlow::Continue(())
    });
    if claims.is_empty() {
        return None;
    }
    if owner(data, job_id)
        .and_then(|task_id| load(data, &task_id))
        .is_some_and(|rec| !rec.acceptance_result.is_empty() && completion_error(&rec).is_none())
    {
        return None;
    }
    let events = read_tool_events(data, job_id);
    claims.into_iter().find_map(|(claim, action, operations)| {
        (!events.iter().any(|event| {
            event.succeeded()
                && match claim {
                    "回读" => event.is_readback(),
                    "写入" => {
                        matches!(event.action.as_str(), "写入文件" | "修改文件" | "修改")
                            || raw_tool_is_write(&event.action)
                            || (event.action == "管理笔记"
                                && matches!(event.operation(), "write" | "edit"))
                    }
                    _ => event.action == action && operations.contains(&event.operation()),
                }
        }))
        .then_some(claim)
    })
}

fn claim_heading(line: &str) -> Option<&str> {
    if let Some((marks, title)) = line.split_once(' ') {
        if !marks.is_empty() && marks.bytes().all(|byte| byte == b'#') {
            return Some(title);
        }
    }
    let (title, suffix) = line.strip_prefix("**")?.split_once("**")?;
    let suffix = suffix.trim_end_matches(['：', ':']).trim();
    (suffix.is_empty() || (suffix.starts_with('（') && suffix.ends_with('）'))).then_some(title)
}

fn historical_statement(sentence: &str, historical_bullet: bool) -> bool {
    let sourced = sentence.split_once(['：', ':']).is_some_and(|(prefix, _)| {
        matches!(
            prefix.trim_start_matches(['-', '*', ' ']).trim(),
            "快照显示" | "历史记录显示" | "据快照" | "据历史记录"
        )
    });
    (historical_bullet || sourced)
        && !["本轮", "这轮", "本次", "刚刚", "我已", "我们已"]
            .iter()
            .any(|marker| sentence.contains(marker))
}

fn without_example_cells(text: &str) -> Cow<'_, str> {
    if !text.contains('|') {
        return text.into();
    }
    let mut output = String::new();
    let mut cursor = 0;
    let mut header = false;
    let mut column = 0;
    let mut examples = Vec::new();
    let mut title = String::new();
    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::TableHead) => {
                header = true;
                column = 0;
                examples.clear();
            }
            Event::End(TagEnd::TableHead) => header = false,
            Event::Start(Tag::TableRow) => column = 0,
            Event::Start(Tag::TableCell) if header => title.clear(),
            Event::Text(value) | Event::Code(value) if header => title.push_str(&value),
            Event::Start(Tag::TableCell) if examples.contains(&column) => {
                output.push_str(&text[cursor..range.start]);
                output.push(' ');
                cursor = range.end;
            }
            Event::End(TagEnd::TableCell) => {
                if header
                    && matches!(
                        title.trim(),
                        "示例" | "举例" | "关键词示例" | "声明关键词（举例）" | "声明关键词(举例)"
                    )
                {
                    examples.push(column);
                }
                column += 1;
            }
            _ => {}
        }
    }
    if cursor == 0 {
        return text.into();
    }
    output.push_str(&text[cursor..]);
    output.into()
}

fn without_quoted_text(line: &str) -> Cow<'_, str> {
    let opener_at = |text: &str| {
        text.char_indices()
            .find(|&(_, ch)| matches!(ch, '「' | '『' | '“' | '"'))
    };
    let Some((mut start, mut opener)) = opener_at(line) else {
        return Cow::Borrowed(line);
    };
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let closer = match opener {
            '「' => '」',
            '『' => '』',
            '“' => '”',
            other => other,
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + opener.len_utf8()..];
        if let Some(end) = rest.find(closer) {
            out.push(' ');
            rest = &rest[end + closer.len_utf8()..];
        } else {
            out.push(opener);
        }
        let Some(next) = opener_at(rest) else {
            break;
        };
        (start, opener) = next;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// 让位快照用：按发生顺序取该 job 的工具事件「动作 + 结果」行。
///
/// 交接卡要自带落点（路径、提交号、卡号），这些只在工具事件里有；
/// 不调模型写摘要，避免摘要本身再占一次对话 lane。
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
