//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::ledger::step_summary::outcome;
use crate::ledger::task::TaskStatus;
use rumi_core::protocol::{StepStatus, Task, TaskAction, TaskConfirmation, TaskStep};

/// 列表分组只影响展示，不改变任务状态及控制动作。
pub(super) fn group(status: &str) -> usize {
    match status {
        "blocked" => 0,
        "inflight" | "running" | "tool-wait" | "waiting" => 1,
        "queued" | "planned" | "scheduled" | "paused" => 2,
        _ => 3,
    }
}

/// 任务列表筛选：活跃 / 已结束两档常驻，最近删除只在真有软删卡时出现。
/// 「最近删除」默认不选中，翻它才向 hub 要一次数据，平时不占推送。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    Active,
    Ended,
    Deleted,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Filter::Active => "活跃",
            Filter::Ended => "已结束",
            Filter::Deleted => "最近删除",
        }
    }

    /// 作用于整个任务列表，不再只过滤某一组。
    /// 「最近删除」的来源不是状态而是软删标记，由 `tasks::State` 另行判定。
    pub(super) fn matches(self, status: &str) -> bool {
        match self {
            Filter::Deleted => false,
            filter => ended(status) == matches!(filter, Filter::Ended),
        }
    }
}

/// 列表行的一列状态字符：待决=等人拍板、运行中=实心、待开始=空心、已结束=叉。
/// Tasks 与 Cron 共用，保证两段列表同列同形。
pub(super) fn list_glyph(status: &str) -> char {
    match group(status) {
        0 => '?',
        1 => '●',
        2 => '○',
        _ => '×',
    }
}

pub(super) fn pending_confirmation(task: &Task) -> Option<&TaskConfirmation> {
    task.confirmation
        .as_ref()
        .filter(|confirmation| task.status == "blocked" && confirmation.is_pending())
}

/// 只影响列表归类；真实执行状态仍用于进度和控制动作。
pub(super) fn list_status(task: &Task) -> &str {
    if task.status == "blocked" && pending_confirmation(task).is_none() {
        "paused"
    } else if task.title.starts_with("[WIP]") && task.status == "queued" {
        "planned"
    } else {
        &task.status
    }
}

/// 已结束的任务不再占任务列表：完成、停止、失败都已在收尾时落成 `P-` 日记。
/// 暂停、阻塞都还要接着处理，仍留在活跃列表里。
pub(super) fn ended(status: &str) -> bool {
    status == "accepted"
        || TaskStatus::from_name(status).is_some_and(TaskStatus::is_execution_terminal)
}

pub(super) const GROUPS: [&str; 4] = ["待决", "运行中", "待开始", "已结束"];

/// 列表里的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ListRow {
    Header(&'static str),
    Blank,
    Task(usize),
}

/// statuses 须已按 group 排好。返回行序列和每个任务所在行号。
pub(super) fn list_rows(statuses: &[&str]) -> (Vec<ListRow>, Vec<usize>) {
    let mut rows = Vec::new();
    let mut at = Vec::with_capacity(statuses.len());
    let mut last = None;
    for (i, status) in statuses.iter().enumerate() {
        let g = group(status);
        if last != Some(g) {
            if last.is_some() {
                rows.push(ListRow::Blank);
            }
            rows.push(ListRow::Header(GROUPS[g]));
            last = Some(g);
        }
        at.push(rows.len());
        rows.push(ListRow::Task(i));
    }
    (rows, at)
}

pub(super) fn priority_meta(priority: i32) -> String {
    let tier = crate::ledger::task::tier_from_priority(priority);
    format!("{}（{}）", tier.code(), tier.note())
}

fn flat_title(raw: &str) -> String {
    let mut parts = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    let mut out = String::new();
    while let Some(part) = parts.next() {
        out.push_str(part);
        if parts.peek().is_some() {
            out.push(' ');
        }
    }
    out
}

/// 详情的一行，按层次着色（tasks.rs 负责配色）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Detail {
    Head(String),
    Title(String),
    Goal(String),
    Markdown(String),
    Result(String),
    Addition {
        source: String,
        job_id: String,
        round: u32,
        text: String,
        last: bool,
    },
    Progress(String),
    Body(String),
    Meta(String),
    /// 一节链接行：文本已拼好（同笔记页 `› <标签>`），样式是 mention + 下划线。
    StepsStart,
    Step(StepStatus, String),
    AnswerSubmit,
    /// 待决选项行：颜色区分、点击直接作答（仍走 Enter 确认护栏）。
    AnswerOption {
        index: usize,
        label: String,
        cost: String,
        is_default: bool,
    },
    Blank,
}

pub(super) fn external_link_label(link: &rumi_core::protocol::TaskExternalLink) -> String {
    let label = link.label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    match link.kind.as_str() {
        "llm" => "LLM 会话".into(),
        "pr" => {
            let id = link.r#ref.trim();
            if id.is_empty() {
                "PR".into()
            } else {
                format!("PR #{id}")
            }
        }
        "branch" => "分支".into(),
        _ => "外部链接".into(),
    }
}

fn execution_stopped(task: &Task) -> bool {
    TaskStatus::from_phase(&task.status, &task.result)
        .is_some_and(|status| status.is_execution_terminal() || status == TaskStatus::Paused)
}

fn active_running_step_index(task: &Task, steps: &[TaskStep]) -> Option<usize> {
    if execution_stopped(task) {
        return None;
    }
    let index = steps
        .iter()
        .enumerate()
        .rfind(|(_, step)| step.status == StepStatus::Running)
        .map(|(index, _)| index)?;
    let has_finished_after = steps[index + 1..].iter().any(|step| {
        matches!(
            step.status,
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
        )
    });
    (!has_finished_after).then_some(index)
}

fn is_inline_step_outcome(status: StepStatus, trimmed: &str) -> bool {
    match status {
        StepStatus::Done => {
            trimmed == "完成" || (trimmed.starts_with("完成（") && trimmed.ends_with('）'))
        }
        StepStatus::Failed => trimmed.starts_with("失败（") && trimmed.ends_with('）'),
        _ => false,
    }
}

fn step_outcome(status: StepStatus, inline: Option<&str>) -> String {
    if let Some(text) = inline {
        return format!(" · {text}");
    }
    match status {
        StepStatus::Done => String::new(),
        _ => outcome(status).to_string(),
    }
}

fn span(task: &Task, step: &TaskStep, next: Option<&TaskStep>, now: u64, active: bool) -> String {
    let end = if active && !execution_stopped(task) {
        Some(now)
    } else if step.ended_ms > 0 {
        Some(step.ended_ms)
    } else if next.is_some_and(|step| step.started_ms > 0) {
        next.map(|step| step.started_ms)
    } else if task.updated_ms > 0 {
        Some(task.updated_ms)
    } else {
        None
    };
    let elapsed = end
        .unwrap_or(step.started_ms)
        .saturating_sub(step.started_ms);
    if step.started_ms > 0 && elapsed > 60_000 {
        format!(" · {} s", elapsed / 1000)
    } else {
        String::new()
    }
}

fn visible_step_line(line: &str) -> bool {
    let line = line.replace(['*', '`'], "");
    !["acceptance_done", "闭环继续"]
        .iter()
        .any(|forbidden| line.contains(forbidden))
}

fn normalize_goal_markdown(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let normalize = |title: &str, raw: &str, out: &mut Vec<String>| {
            out.push(format!("### {title}"));
            let rest = raw[title.len() + '：'.len_utf8()..].trim();
            if !rest.is_empty() {
                out.push(rest.to_string());
            }
        };
        if trimmed.starts_with("目标：") {
            normalize("目标", trimmed, &mut out);
        } else if trimmed.starts_with("范围：") {
            normalize("范围", trimmed, &mut out);
        } else if trimmed.starts_with("验收：") {
            normalize("验收", trimmed, &mut out);
        } else if trimmed.starts_with("禁区：") {
            normalize("禁区", trimmed, &mut out);
        } else if trimmed.starts_with("步骤：") {
            normalize("步骤", trimmed, &mut out);
        } else {
            out.push(line.to_string());
        }
    }
    out.join("\n").trim().to_string()
}

fn waiting_targets(task: &Task, live: Option<&str>) -> Vec<String> {
    if task.status != "queued" {
        return Vec::new();
    }
    let mut targets = Vec::new();
    if let Some(text) = live {
        for prefix in ["等待设备 ", "等待任务 ", "等待依赖 "] {
            if let Some(rest) = text.split(prefix).nth(1) {
                let object = rest
                    .split(['（', '）', '，', ',', '；', ';', '。', '\n'])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !object.is_empty() {
                    targets.push(format!("{prefix}{object}"));
                }
            }
        }
    }
    targets.extend(
        task.resources
            .iter()
            .filter(|resource| {
                resource.starts_with("file:")
                    || resource.starts_with("device:")
                    || resource.starts_with("task:")
            })
            .cloned(),
    );
    targets.sort();
    targets.dedup();
    targets
}

fn step_progress_text(line: &str) -> Option<String> {
    let text = super::net_apply::normalize_step_progress_text(line);
    (!text.is_empty()).then(|| text.to_string())
}

fn decision(out: &mut Vec<Detail>, confirmation: &rumi_core::protocol::TaskConfirmation) {
    if let Some(answer) = &confirmation.answer {
        out.push(Detail::Meta(
            if confirmation.withdrawn {
                "  决策 · 已撤回（旧链接已失效）"
            } else {
                "  决策 · 已提交"
            }
            .into(),
        ));
        out.push(Detail::Body(format!("  {}", confirmation.question.prompt)));
        if let Some(option) = confirmation
            .question
            .options
            .iter()
            .find(|option| answer.choice.as_ref() == Some(&option.id))
        {
            out.push(Detail::Body(format!("  已选：{}", option.label)));
        }
        if !answer.text.is_empty() {
            out.push(Detail::Body(format!("  回答：{}", answer.text)));
        }
    } else {
        let title = confirmation.question.title.trim();
        out.push(Detail::Meta(if title.is_empty() {
            "  待决策".into()
        } else {
            format!("  待决策 · {title}")
        }));
        out.push(Detail::Body(format!("  {}", confirmation.question.prompt)));
        for (index, option) in confirmation.question.options.iter().enumerate() {
            out.push(Detail::AnswerOption {
                index,
                label: option.label.trim().to_string(),
                cost: option.cost.trim().to_string(),
                is_default: confirmation.question.default_option.as_deref()
                    == Some(option.id.as_str()),
            });
        }
        out.push(Detail::AnswerSubmit);
    }
}

fn without_title<'a>(text: &'a str, title: &str) -> &'a str {
    match text.split_once('\n') {
        Some((first, rest)) if first.trim() == title => rest.trim(),
        _ if text == title => "",
        _ => text,
    }
}

fn next_addition(text: &str, from: usize) -> Option<(usize, String, u32, usize)> {
    const MARKER: &str = "\n\n新增要求（来源 ";
    text[from..].match_indices(MARKER).find_map(|(offset, _)| {
        let offset = from + offset;
        let (header, body) = text[offset + MARKER.len()..].split_once('\n')?;
        let (source, round) = if let Some(header) = header.strip_suffix(" 轮）：") {
            let (source, round) = header.rsplit_once(" 第 ")?;
            let round = round.parse::<u32>().ok()?;
            if source.is_empty() || round == 0 {
                return None;
            }
            (source.to_string(), round)
        } else {
            let source = header.strip_suffix("）：")?;
            if source.is_empty() {
                return None;
            }
            (source.to_string(), 0)
        };
        Some((offset, source, round, text.len() - body.len()))
    })
}

fn goal(out: &mut Vec<Detail>, title: &str, text: &str) {
    let mut addition = next_addition(text, 0);
    let main = text[..addition.as_ref().map_or(text.len(), |a| a.0)].trim();
    let body = without_title(main, title);
    if !body.is_empty() {
        out.push(Detail::Blank);
        out.push(Detail::Goal(normalize_goal_markdown(body)));
    }

    while let Some((offset, job_id, round, start)) = addition {
        let previous = text[..offset].trim();
        let repeated = [previous, main]
            .into_iter()
            .filter(|prefix| !prefix.is_empty())
            .filter(|prefix| {
                text[start..].strip_prefix(prefix).is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n")
                })
            })
            .max_by_key(|prefix| prefix.len());
        let body_start = repeated.map_or(start, |prefix| {
            let mut next = start + prefix.len();
            while text[next..].starts_with(['\n', '\r', ' ']) {
                next += text[next..].chars().next().unwrap().len_utf8();
            }
            next
        });
        let next = next_addition(text, body_start);
        let end = next.as_ref().map_or(text.len(), |a| a.0);
        let body = text[body_start..end].trim();
        out.push(Detail::Addition {
            source: job_id.clone(),
            job_id,
            round,
            text: body.to_string(),
            last: next.is_none(),
        });
        addition = next;
    }
}

fn parse_update_check(text: &str) -> Option<((String, u32), String)> {
    let tail = text.strip_prefix("[来源 ")?;
    let (head, body) = tail.split_once("] ")?;
    let (id, round) = head.rsplit_once(" 第 ")?;
    let round = round.strip_suffix(" 轮")?.parse::<u32>().ok()?;
    (!id.trim().is_empty() && round > 0).then(|| ((id.to_string(), round), body.to_string()))
}

/// 追问落地后上一轮的结论已经不作数：这一段只留一行说明，等这一轮的结论写回来。
const SUPERSEDED_RESULT: &str = "上一轮结论已作废，等这一轮结束再更新";

fn append_result(out: &mut Vec<Detail>, result: &str, superseded: bool) {
    let result = result.trim();
    if result.is_empty() {
        return;
    }
    out.push(Detail::Blank);
    out.push(Detail::Head("结果".into()));
    if superseded {
        out.push(Detail::Meta(SUPERSEDED_RESULT.into()));
        return;
    }
    out.push(Detail::Result(result.to_string()));
}

/// 结论段判据：卡上挂着一条「新增要求」（追问），而这一轮还没结出结论。
///
/// 只看轮次事实——卡上有没有更晚的追问、这一轮是否已经结束；`done`／`failed`／
/// `cancelled` 三种终态才算这一轮的结论写回来了。不从结论文本反推：追问正文里
/// 写什么都不影响判据。没有追问的卡直接返回 false，结论段渲染逐字节不变。
fn superseded_by_addition(task: &Task, rows: &[Detail]) -> bool {
    if task.result.trim().is_empty() {
        return false;
    }
    if !rows
        .iter()
        .any(|row| matches!(row, Detail::Addition { .. }))
    {
        return false;
    }
    !matches!(
        crate::ledger::task::TaskStatus::from_phase(&task.status, &task.result),
        Some(
            crate::ledger::task::TaskStatus::Done
                | crate::ledger::task::TaskStatus::Failed
                | crate::ledger::task::TaskStatus::Cancelled
                | crate::ledger::task::TaskStatus::NotExecuted
        )
    )
}

pub(super) fn events_detail(events: &[TaskStep]) -> Vec<Detail> {
    let mut out = vec![Detail::Head(format!("事件 · {} 条（只读）", events.len()))];
    for step in events {
        out.push(Detail::Blank);
        let stamp = if step.started_ms > 0 {
            crate::ledger::format_ts(step.started_ms)
        } else {
            String::new()
        };
        let title = step.title.trim();
        let head = if stamp.is_empty() {
            format!(
                "{} {:>2}. {}",
                crate::ledger::control::mark(step.status),
                step.n,
                title
            )
        } else {
            format!(
                "{} {:>2}. {} · {stamp}",
                crate::ledger::control::mark(step.status),
                step.n,
                title
            )
        };
        out.push(Detail::Meta(head));
        for line in step.summary.lines() {
            if !line.trim().is_empty() {
                out.push(Detail::Body(format!("  {line}")));
            }
        }
    }
    out
}

/// 目标置顶，进展和决策归入步骤；旧问题无步骤归属时仍可展示。
pub(super) fn detail(
    task: &Task,
    steps: &[TaskStep],
    live: Option<&str>,
    _updated: &str,
) -> Vec<Detail> {
    let paused = task.status == "paused";
    let pause_note = paused.then(|| {
        format!(
            "已暂停：{}",
            match task.result.trim() {
                "" | rumi_core::protocol::STOPPED => "原因未记录",
                reason => reason,
            }
        )
    });
    let mut live = pause_note.as_deref().or(live.filter(|x| !x.is_empty()));
    let active_running = active_running_step_index(task, steps);
    let progress = |text: &str| {
        let text = format!("  {text}");
        if paused {
            Detail::Meta(text)
        } else {
            Detail::Progress(text)
        }
    };
    let target = task
        .confirmation
        .as_ref()
        .map(|c| c.step)
        .filter(|n| *n > 0)
        .or_else(|| steps.iter().find(|s| s.n == task.cursor).map(|s| s.n))
        .or_else(|| {
            steps
                .iter()
                .find(|s| s.status == StepStatus::Running)
                .map(|s| s.n)
        })
        .or_else(|| {
            steps
                .iter()
                .find(|s| s.status == StepStatus::Pending)
                .map(|s| s.n)
        })
        .or_else(|| steps.last().map(|s| s.n));
    let target_visible = true;
    let title = flat_title(&task.title);
    let mut out = Vec::new();
    let display_title = if task.status.trim().is_empty() {
        title.clone()
    } else {
        format!("{} · {}", title, task.status)
    };
    out.push(Detail::Title(display_title));
    goal(&mut out, &title, task.goal.trim());
    let additions: Vec<_> = out
        .iter()
        .filter_map(|line| match line {
            Detail::Addition {
                job_id,
                round,
                text,
                last,
                ..
            } => Some((job_id.clone(), *round, text.clone(), *last)),
            _ => None,
        })
        .collect();
    if !additions.is_empty() {
        let mut outputs = std::collections::HashMap::new();
        for check in &task.acceptance {
            if let Some((key, value)) = parse_update_check(check) {
                outputs.entry(key).or_insert(value);
            }
        }
        out.retain(|line| !matches!(line, Detail::Addition { .. }));
        for (id, round, input, last) in additions {
            let output = outputs.remove(&(id.clone(), round)).unwrap_or_default();
            if input.trim().is_empty() && output.trim().is_empty() {
                continue;
            }
            out.push(Detail::Addition {
                source: id.clone(),
                job_id: id,
                round,
                text: input,
                last,
            });
            if !output.trim().is_empty() {
                out.push(Detail::Meta(format!("  · 依据：{}", output.trim())));
            }
        }
    }
    out.retain(|row| !matches!(row, Detail::Goal(text) if text.trim().is_empty()));
    if matches!(
        task.status.as_str(),
        "blocked" | "paused" | "failed" | "error"
    ) && !task.delivery_result.trim().is_empty()
    {
        out.push(Detail::Blank);
        out.push(Detail::Head("已交付 · 执行者原报告（未必通过验收）".into()));
        out.push(Detail::Markdown(task.delivery_result.clone()));
    }
    if !task.acceptance.is_empty() {
        let mut lines = Vec::new();
        let mut done = 0;
        let mut failed = 0;
        let mut unverified = 0;
        for result in
            rumi_core::protocol::acceptance_checks(&task.acceptance, &task.acceptance_result)
                .iter()
                .filter(|result| visible_step_line(&result.text))
        {
            let passed = result.result == "pass";
            if passed {
                done += 1;
            } else if result.result == "fail" {
                failed += 1;
            } else {
                unverified += 1;
            }
            lines.push(format!(
                "- [{}] {}",
                if passed { "x" } else { " " },
                result.text
            ));
            lines.push(format!("  - {}；{}", result.label(), result.evidence));
        }
        let total = lines.iter().filter(|line| line.starts_with("- [")).count();
        out.push(Detail::Blank);
        out.push(Detail::Markdown(format!(
            "### 验收：通过 {done}/{total} · 未通过 {failed} · 未验证 {unverified}\n{}",
            lines.join("\n")
        )));
    }
    if !task.no_go.is_empty() || !task.scope_note.is_empty() {
        let mut lines = Vec::new();
        if !task.scope_note.is_empty() {
            lines.push(format!("- 范围：{}", task.scope_note));
        }
        lines.extend(task.no_go.iter().map(|x| format!("- 不做：{x}")));
        out.push(Detail::Blank);
        out.push(Detail::Markdown(format!(
            "### 范围与禁区\n{}",
            lines.join("\n")
        )));
    }
    if matches!(task.status.as_str(), "blocked" | "failed" | "error") {
        let pending = pending_confirmation(task);
        let notice = if let Some(confirmation) = pending {
            format!("待决：{}", confirmation.question.prompt.trim())
        } else {
            let reason = task
                .result
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && visible_step_line(line))
                .unwrap_or("原因未记录");
            format!("阻塞：{}", reason.strip_prefix("卡点：").unwrap_or(reason))
        };
        out.push(Detail::Blank);
        out.push(Detail::Head(notice));
    }
    if !steps.is_empty() || live.is_some() || task.confirmation.is_some() {
        let now = rumi_core::protocol::now_ms();
        out.push(Detail::Blank);
        out.push(Detail::StepsStart);
        for (index, s) in steps.iter().enumerate() {
            let agent = if s.agent.is_empty() {
                task.runner.as_str()
            } else {
                s.agent.as_str()
            };
            let agent = if agent.is_empty() || rumi_core::protocol::is_rumi(agent) {
                String::new()
            } else {
                format!("  {agent}")
            };
            let safe_title = s
                .title
                .lines()
                .filter(|line| visible_step_line(line))
                .collect::<Vec<_>>()
                .join(" ");
            let title = super::net_apply::normalize_step_progress_text(&safe_title);
            let title = if title.is_empty() {
                safe_title.as_str()
            } else {
                title.as_str()
            };
            let active = active_running == Some(index);
            let display_status = if s.status == StepStatus::Running && !active {
                StepStatus::Done
            } else {
                s.status
            };
            let summary = crate::ledger::step_summary::with_progress(
                &s.summary,
                if active { live.take() } else { None },
                display_status,
            );
            let mut inline_outcome = None;
            let mut body_lines = Vec::new();
            for line in summary.lines().filter(|line| visible_step_line(line)) {
                let trimmed = line.trim();
                if trimmed.is_empty()
                    || trimmed == "过"
                    || (display_status == StepStatus::Failed && trimmed == "失败")
                {
                    continue;
                }
                if inline_outcome.is_none() && is_inline_step_outcome(display_status, trimmed) {
                    inline_outcome = Some(trimmed.to_string());
                    continue;
                }
                body_lines.push(line);
            }
            let outcome = if s.status == StepStatus::Running && !active && inline_outcome.is_none()
            {
                String::new()
            } else {
                step_outcome(display_status, inline_outcome.as_deref())
            };
            let elapsed = if inline_outcome.is_some() {
                String::new()
            } else {
                span(task, s, steps.get(index + 1), now, active)
            };
            out.push(Detail::Step(
                display_status,
                format!(
                    "{} {:>2}. {}{agent}{}{}",
                    crate::ledger::control::mark(display_status),
                    s.n,
                    title,
                    outcome,
                    elapsed
                ),
            ));
            for line in body_lines {
                out.push(if active && !crate::ledger::step_summary::is_action(line) {
                    progress(line)
                } else {
                    Detail::Meta(format!("  {line}"))
                });
            }
            for confirmation in &s.confirmations {
                if !task
                    .confirmation
                    .as_ref()
                    .is_some_and(|active| active.question.id == confirmation.question.id)
                {
                    decision(&mut out, confirmation);
                }
            }
            if target == Some(s.n) {
                if let Some(confirmation) = &task.confirmation {
                    decision(&mut out, confirmation);
                }
            }
        }
        if let Some(live) = live {
            let live_running = !execution_stopped(task);
            let status = if live_running {
                StepStatus::Running
            } else {
                StepStatus::Done
            };
            let live = crate::ledger::step_summary::normalize(live, status);
            let mut live_lines = live
                .lines()
                .filter(|line| visible_step_line(line))
                .filter_map(step_progress_text);
            if live_running {
                if let Some(first) = live_lines.next() {
                    let next_n = steps.last().map_or(1, |s| s.n.saturating_add(1));
                    out.push(Detail::Step(
                        StepStatus::Running,
                        format!(
                            "{} {:>2}. {first}",
                            crate::ledger::control::mark(StepStatus::Running),
                            next_n
                        ),
                    ));
                    for text in live_lines {
                        out.push(progress(&text));
                    }
                }
            } else {
                for text in live_lines {
                    out.push(Detail::Meta(format!("  {text}")));
                }
            }
        }
        // 无步骤的卡（简单卡）：待决直接渲染，不依赖步骤定位。
        if steps.is_empty() {
            if let Some(confirmation) = &task.confirmation {
                decision(&mut out, confirmation);
            }
        }
    }
    if !target_visible {
        if let Some(confirmation) = &task.confirmation {
            if steps.iter().any(|s| Some(s.n) == target) {
                out.push(Detail::Head(format!(
                    "决策（第 {} 步已折叠）",
                    confirmation.step
                )));
            }
            decision(&mut out, confirmation);
        }
    }
    let superseded = superseded_by_addition(task, &out);
    append_result(&mut out, &task.result, superseded);
    // 底部只剩执行态信息；四项全空时连分隔空行都不出，底部保持干净。
    let mut exec_meta = Vec::new();
    if task.queue_order > 0 {
        exec_meta.push(Detail::Meta(format!(
            "计划执行 · 排队 #{}（出队时重检冲突，不抢占）",
            task.queue_order
        )));
    }
    let waiting = waiting_targets(task, live);
    if !waiting.is_empty() {
        exec_meta.push(Detail::Meta(format!("等待对象：{}", waiting.join(", "))));
    }
    if !task.resources.is_empty() {
        exec_meta.push(Detail::Meta(format!("资源：{}", task.resources.join(", "))));
    }
    if !task.depends_on.is_empty() {
        exec_meta.push(Detail::Meta(format!(
            "依赖：{}",
            task.depends_on.join(", ")
        )));
    }
    if !exec_meta.is_empty() {
        out.push(Detail::Blank);
        out.extend(exec_meta);
    }
    out
}

/// 空格：运行中→暂停；paused/blocked→继续；planned/queued→启动；cancelled→重启。
pub(super) fn toggle_action(task: &Task) -> Result<TaskAction, (&'static str, &'static str)> {
    if super::cron::is_booking(&task.id) {
        return Err(("预约只读", "预约行只读，Enter 查看定时"));
    }
    if task.status != "cancelled"
        && task
            .confirmation
            .as_ref()
            .is_some_and(TaskConfirmation::is_pending)
    {
        return Err(("先答待决策", "请先回答步骤中的待决策（i 编辑）"));
    }
    match task.status.as_str() {
        "inflight" | "running" | "tool-wait" | "waiting" => Ok(TaskAction::Pause),
        "paused" | "blocked" => Ok(TaskAction::Resume),
        "planned" | "queued" | "cancelled" => Ok(TaskAction::Start),
        _ => Err(("不可用", "任务已结束，没有可暂停或继续的")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(goal: &str) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "1a24test-1",
            "job_id": "job-1",
            "scope": "room",
            "peer": null,
            "from": "me",
            "runner": "mac",
            "status": "running",
            "result": "",
            "updated_ms": 1,
            "goal": goal,
            "title": "任务",
        }))
        .expect("task")
    }

    #[test]
    fn only_a_live_confirmation_places_a_blocked_card_in_the_decision_group() {
        let mut task = card("目标");
        task.status = "blocked".into();
        assert_ne!(group(list_status(&task)), group("blocked"));
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            step: 0,
            question: Default::default(),
            answer: None,
            withdrawn: false,
        });
        assert_eq!(group(list_status(&task)), group("blocked"));
        task.confirmation.as_mut().unwrap().withdrawn = true;
        assert_ne!(group(list_status(&task)), group("blocked"));
    }

    /// 待决详情要列出可点选项：默认项带 ▸ 标记，cost 原样保留。
    #[test]
    fn pending_decision_lists_options_with_default_marked() {
        let mut task = card("目标");
        task.status = "blocked".into();
        task.steps = vec![serde_json::from_value(serde_json::json!({
            "n": 1, "title": "执行", "status": "done", "summary": ""
        }))
        .expect("step")];
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            step: 1,
            question: rumi_core::protocol::TaskQuestion {
                id: "q1".into(),
                version: "v1".into(),
                title: "结案确认".into(),
                prompt: "执行已收口，是否结案？".into(),
                options: vec![
                    rumi_core::protocol::TaskOption {
                        id: "close".into(),
                        label: "结案".into(),
                        ..Default::default()
                    },
                    rumi_core::protocol::TaskOption {
                        id: "continue".into(),
                        label: "继续处理".into(),
                        cost: "重新派单".into(),
                        ..Default::default()
                    },
                ],
                default_option: Some("close".into()),
                ..Default::default()
            },
            answer: None,
            withdrawn: false,
        });
        let out = detail(&task, &task.steps, None, "");
        assert!(
            out.iter()
                .any(|row| matches!(row, Detail::Meta(text) if text == "  待决策 · 结案确认")),
            "{out:?}"
        );
        let options: Vec<_> = out
            .iter()
            .filter_map(|row| match row {
                Detail::AnswerOption {
                    index,
                    label,
                    cost,
                    is_default,
                } => Some((*index, label.as_str(), cost.as_str(), *is_default)),
                _ => None,
            })
            .collect();
        assert_eq!(
            options,
            vec![(0, "结案", "", true), (1, "继续处理", "重新派单", false)]
        );
        assert!(out.iter().any(|row| matches!(row, Detail::AnswerSubmit)));
    }

    #[test]
    fn multiline_title_is_flattened_in_detail_title() {
        let mut task = card("前半段");
        task.title = "前半段\n后半段".into();
        task.status = "inflight".into();
        let out = detail(&task, &[], None, "");
        assert!(
            out.iter().any(
                |row| matches!(row, Detail::Title(text) if text == "前半段 后半段 · inflight")
            ),
            "{out:?}"
        );
    }

    /// 底部只留执行态：队列、等待、资源、依赖。
    #[test]
    fn bottom_meta_keeps_only_exec_state() {
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "1a24test-2",
            "job_id": "job-2",
            "scope": "room",
            "peer": null,
            "from": "me",
            "runner": "mac",
            "title": "底部只留执行态",
            "status": "running",
            "result": "",
            "updated_ms": 1,
            "goal": "做点事",
            "queue_order": 3,
            "resources": ["mac"],
            "depends_on": ["1a24test-1"],
        }))
        .expect("task");
        let out = detail(&task, &[], None, "");
        let goal = out
            .iter()
            .position(|row| matches!(row, Detail::Goal(_)))
            .expect("目标正文");
        let mut index = goal + 1;
        assert!(
            matches!(out.get(index), Some(Detail::Blank)),
            "执行态前留一行空：{out:?}"
        );
        index += 1;
        let tail = &out[index..];
        let exec: Vec<String> = tail
            .iter()
            .filter_map(|row| match row {
                Detail::Meta(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(exec.len(), tail.len(), "底部只该有 meta 行：{out:?}");
        assert_eq!(exec.len(), 3, "队列／资源／依赖各一行：{exec:?}");
        assert!(exec[0].starts_with("计划执行 · 排队 #3"), "{exec:?}");
        assert!(exec[1].starts_with("资源：mac"), "{exec:?}");
        assert!(exec[2].starts_with("依赖：1a24test-1"), "{exec:?}");
    }

    /// 带追问的卡：`新增要求（来源 …）` 落在目标末尾，正文与结论分开判。
    const FOLLOWED_UP: &str = "做点事\n\n新增要求（来源 mac）：\n上一轮之后又补了一条";

    fn card_with(status: &str, result: &str, goal: &str) -> Task {
        let mut task = card(goal);
        task.status = status.to_string();
        task.result = result.to_string();
        task
    }

    #[test]
    fn blocked_delivery_shows_executor_report_and_partial_acceptance_separately() {
        let mut task = card_with("blocked", "验收未齐", "核对产物");
        task.delivery_result = "执行者报告".into();
        task.acceptance = vec!["核对源码".into(), "验证构建".into()];
        task.acceptance_result = vec![
            rumi_core::protocol::AcceptanceResult {
                text: "核对源码".into(),
                result: "pass".into(),
                evidence: "search [receipt]".into(),
                step: 0,
            },
            rumi_core::protocol::AcceptanceResult {
                text: "验证构建".into(),
                result: "unverified".into(),
                evidence: "缺独立构建回执".into(),
                step: 0,
            },
        ];
        let rows = detail(&task, &[], None, "");
        assert!(rows
            .iter()
            .any(|row| matches!(row, Detail::Markdown(text) if text == "执行者报告")));
        assert!(rows.iter().any(|row| matches!(row, Detail::Markdown(text)
            if text.contains("通过 1/2") && text.contains("缺独立构建回执"))));
        assert!(rows
            .iter()
            .any(|row| matches!(row, Detail::Head(text) if text == "阻塞：验收未齐")));
    }

    /// 追问落地后旧结论不再显示：结论段换成一行作废说明，等这一轮结束再更新。
    #[test]
    fn followup_hides_previous_conclusion() {
        for status in ["planned", "queued", "running", "blocked", "paused"] {
            let out = detail(
                &card_with(status, "上一轮的结论", FOLLOWED_UP),
                &[],
                None,
                "",
            );
            assert!(
                !out.iter()
                    .any(|row| matches!(row, Detail::Result(text) if text == "上一轮的结论")),
                "{status}：追问之后旧结论不该再显示：{out:?}"
            );
            assert!(
                out.iter()
                    .any(|row| matches!(row, Detail::Meta(text) if text == SUPERSEDED_RESULT)),
                "{status}：结论段要留一行作废说明：{out:?}"
            );
        }
    }

    /// 这一轮结束、结论写回来了：照旧显示新结论，不留作废说明。
    #[test]
    fn conclusion_after_followup_is_shown_as_before() {
        for status in ["done", "failed", "cancelled", "not_executed"] {
            let out = detail(
                &card_with(status, "这一轮的结论", FOLLOWED_UP),
                &[],
                None,
                "",
            );
            assert!(
                out.iter()
                    .any(|row| matches!(row, Detail::Result(text) if text == "这一轮的结论")),
                "{status}：结论写回来了就照旧显示：{out:?}"
            );
            assert!(
                !out.iter()
                    .any(|row| matches!(row, Detail::Meta(text) if text == SUPERSEDED_RESULT)),
                "{status}：不留作废说明：{out:?}"
            );
        }
    }

    /// 没有追问的卡：结论段逐行不变。
    #[test]
    fn card_without_followup_keeps_its_result() {
        let out = detail(
            &card_with("running", "这一轮的结论", "做点事"),
            &[],
            None,
            "",
        );
        assert!(
            out.iter()
                .any(|row| matches!(row, Detail::Result(text) if text == "这一轮的结论")),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|row| matches!(row, Detail::Meta(text) if text == SUPERSEDED_RESULT)),
            "{out:?}"
        );
    }
}
