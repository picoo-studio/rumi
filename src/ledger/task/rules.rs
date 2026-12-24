//! Requirements, plan mapping and dispatch validation.
//!
//! 卡 = 目标 + TODO（见 P-Rumi-任务机制极简化设计）。
//! 逐项验收、完成门禁、待决确认与尺寸软警告已删除；这里只保留
//! 需求追加、计划映射与派单坐标校验。

use super::*;
use crate::ledger;

/// 文本比对口径：忽略普通与全角空白、全角半角差异、尾部标点。
/// 折写清单的幂等键用它归一化，措辞差一个标点不算两条事实。
pub(crate) fn normalize_check(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let ch = match ch {
            '\u{3000}' => ' ',
            '。' => '.',
            '，' | '、' => ',',
            '；' => ';',
            '：' => ':',
            other => other,
        };
        let ch = if ('\u{ff01}'..='\u{ff5e}').contains(&ch) {
            char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch)
        } else {
            ch
        };
        if ch.is_whitespace() {
            continue;
        }
        out.push(ch);
    }
    while let Some(last) = out.chars().next_back() {
        if matches!(last, '.' | ',' | ';' | ':') {
            out.pop();
        } else {
            break;
        }
    }
    out
}

pub(crate) fn validate_dispatch_spec(
    spec: &rumi_core::protocol::TaskDispatchSpec,
) -> Result<(), String> {
    let fields = [
        ("input.reference", &spec.input.reference),
        ("input.version", &spec.input.version),
        ("output.reference", &spec.output.reference),
        ("output.subject", &spec.output.subject),
    ];
    for (field, value) in fields {
        if value.chars().any(char::is_control)
            || matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "-" | "?" | "待定" | "未知" | "同上" | "最新" | "latest" | "tbd" | "n/a"
            )
            || (field == "input.version" && value.trim().eq_ignore_ascii_case("head"))
        {
            return Err(format!(
                "create 的 dispatch.{field} 缺少明确坐标或版本：本次未建卡"
            ));
        }
    }
    Ok(())
}

pub const GOAL_MAX_BYTES: usize = 16 * ledger::context::BYTES_PER_KB as usize;

fn has_requirement(rec: &TaskRecord, text: &str) -> bool {
    rec.requirement_updates
        .iter()
        .any(|existing| existing.text.split_whitespace().eq(text.split_whitespace()))
}

pub fn merge_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("续派任务记录不存在")?;
    if rec.deleted {
        return Err("不能续派已删除的任务".into());
    }
    if update.text.trim().is_empty() {
        return Err("续派新增要求不能为空".into());
    }
    if has_requirement(&rec, &update.text) {
        return Ok(rec);
    }
    if rec.original_request.is_empty() {
        rec.original_request = rec.goal.clone();
    }
    if !rec.goal.contains(&rec.original_request) {
        rec.goal = format!("{}\n\n{}", rec.original_request, rec.goal);
    }
    let addition = format!("\n\n新增要求（来源 {}）：\n{}", update.source, update.text);
    if rec.goal.len() + addition.len() > GOAL_MAX_BYTES {
        return Err(format!(
            "任务目标已达上限（{}KB），未追加：请另开任务",
            GOAL_MAX_BYTES / ledger::context::BYTES_PER_KB as usize
        ));
    }
    rec.goal.push_str(&addition);
    // 追加要求后已结案的卡回到 todo：新要求要重新执行与收尾判断。
    if rec.status == TaskStatus::Done {
        rec.status = TaskStatus::Todo;
        rec.finalize_failures = 0;
        rec.self_check = None;
        rec.conclusion.clear();
    } else if rec
        .self_check
        .as_ref()
        .is_some_and(|check| check.blocked.is_some())
    {
        // 用户追加的新要求/新线索可能解除阻塞；旧受阻声明不再代表当前输入。
        rec.self_check = None;
        rec.conclusion.clear();
    }
    // 追加要求＝继续：清除待提出人拍板标记，让新要求重新执行与收尾判断。
    rec.owner_decision = None;
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("续派要求保存失败：{error}"))?;
    Ok(rec)
}

/// 执行途中收到的补充（线索、证据、口径）：只追加需求更新，不动 goal。
/// 与 `merge_requirement` 分工：改目标的走那条，纯补充走这条。
/// 之所以要落卡：执行端只在 job 存活期间接追问，卡片一结一轮就暂停，
/// 下一轮的模型只看得到卡，看不到上一轮 job 里的追问。
pub fn record_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("任务记录不存在")?;
    if rec.deleted {
        return Err("不能向已删除的任务追加补充".into());
    }
    if update.text.trim().is_empty() {
        return Err("补充内容不能为空".into());
    }
    if has_requirement(&rec, &update.text) {
        return Ok(rec);
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("补充保存失败：{error}"))?;
    Ok(rec)
}

/// 轻量相似判断：ASCII 单词按整词、其余（中文等）按单字作为比较单元；
/// 判不准时返回 false（宁可多开任务）。
pub fn similar_request(left: &str, right: &str) -> bool {
    let normalize = |text: &str| {
        let mut units: Vec<String> = Vec::new();
        let mut word = String::new();
        for ch in text.chars().flat_map(char::to_lowercase) {
            if ch.is_ascii_alphanumeric() {
                word.push(ch);
                continue;
            }
            if !word.is_empty() {
                units.push(std::mem::take(&mut word));
            }
            if ch.is_alphanumeric() {
                units.push(ch.to_string());
            }
        }
        if !word.is_empty() {
            units.push(word);
        }
        units
    };
    let left = normalize(left);
    let right = normalize(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (short, long) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if short.len() >= 3
        && long
            .windows(short.len())
            .any(|part| part == short.as_slice())
    {
        return true;
    }

    let longest = left.len().max(right.len());
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut current = Vec::with_capacity(right.len() + 1);
        current.push(i + 1);
        for (j, b) in right.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(a != b)),
            );
        }
        previous = current;
    }
    if previous[right.len()] * 4 <= longest {
        return true;
    }

    let (shorter, longer) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if shorter.len() < 3 {
        return false;
    }
    let mut covered = vec![false; shorter.len()];
    for (index, pair) in shorter.windows(2).enumerate() {
        if longer.windows(2).any(|other| other == pair) {
            covered[index] = true;
            covered[index + 1] = true;
        }
    }
    let shared = covered.into_iter().filter(|covered| *covered).count();
    shared >= 3 && shared * 3 >= shorter.len()
}

fn step_status(s: TodoStatus) -> StepStatus {
    match s {
        TodoStatus::Pending => StepStatus::Pending,
        TodoStatus::InProgress => StepStatus::Running,
        TodoStatus::Completed => StepStatus::Done,
        TodoStatus::Failed => StepStatus::Failed,
        TodoStatus::Skipped => StepStatus::Skipped,
        TodoStatus::NoChange => StepStatus::NoChange,
    }
}

/// 收工回执的 TODO 写回（RUMI_SELFCHECK 的 todos 字段）：没有计划上报工具的
/// 命令式执行器经回执写回账本。只按序号/标题更新已有步骤，不新建、不删除。
/// completed/skipped/failed 必须带摘要（理由），no_change 必须依据充分
///（可沿用已登记的）；失败与跳过都明确保留为未完成。
pub fn apply_receipt_todos(
    steps: &mut [TaskStep],
    items: &[Todo],
    job_id: &str,
    agent: &str,
    now: u64,
) -> bool {
    let mut changed = false;
    for item in items {
        let status = step_status(item.status);
        if !matches!(
            status,
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped | StepStatus::NoChange
        ) {
            continue;
        }
        let found = match item.n {
            Some(n) => steps.iter().position(|s| s.n == n),
            None if !item.title.trim().is_empty() => {
                steps.iter().position(|s| s.title == item.title)
            }
            None => None,
        };
        let Some(index) = found else {
            continue;
        };
        let step = &mut steps[index];
        // 已了结的步骤不回退（除非明确 redo），重复回执幂等。
        if !item.redo
            && matches!(
                step.status,
                StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
            )
        {
            continue;
        }
        let summary_empty = item.summary.trim().is_empty() && step.summary.trim().is_empty();
        let no_change = item
            .no_change
            .clone()
            .or_else(|| step.no_change.clone());
        let substantiated = matches!(
            status,
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
        ) && !summary_empty
            || matches!(status, StepStatus::NoChange)
                && no_change.as_ref().is_some_and(NoChangeNote::is_substantiated);
        if !substantiated {
            continue;
        }
        step.status = status;
        step.no_change = if status == StepStatus::NoChange {
            no_change
        } else {
            None
        };
        if !item.summary.is_empty() && !step.summary.lines().any(|line| line == item.summary) {
            if !step.summary.is_empty() {
                step.summary.push('\n');
            }
            step.summary.push_str(&item.summary);
        }
        if step.started_ms == 0 {
            step.started_ms = now;
        }
        if step.ended_ms == 0 {
            step.ended_ms = now;
        }
        step.job_id = job_id.to_string();
        if !agent.trim().is_empty() {
            step.agent = agent.to_string();
        }
        changed = true;
    }
    changed
}

