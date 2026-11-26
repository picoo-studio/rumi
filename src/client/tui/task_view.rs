//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::jobs::step_summary::outcome;
use crate::protocol::{StepStatus, Task, TaskAction, TaskStep, Todo};

/// 列表分组只影响展示，不改变任务状态及控制动作。
pub(super) fn group(status: &str) -> usize {
    match status {
        "blocked" => 0,
        "inflight" | "running" | "tool-wait" | "waiting" => 1,
        "queued" | "planned" | "scheduled" | "paused" | "cancelled" => 2,
        _ => 3,
    }
}

/// WIP 只影响列表归类；真实执行状态仍用于进度和控制动作。
pub(super) fn list_status(task: &Task) -> &str {
    if task.title.starts_with("[WIP]") && task.status == "queued" {
        "planned"
    } else {
        &task.status
    }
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

pub(super) fn priority_badge(priority: i32) -> String {
    crate::jobs::task::tier_from_priority(priority)
        .code()
        .to_string()
}

pub(super) fn priority_meta(priority: i32) -> String {
    let tier = crate::jobs::task::tier_from_priority(priority);
    format!("优先级 {}（{}）", tier.code(), tier.note())
}

/// 详情的一行，按层次着色（tasks.rs 负责配色）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Detail {
    Head(String),
    Title(String),
    Goal(String),
    Evidence(String),
    Addition {
        source: String,
        job_id: String,
        round: u32,
        text: String,
        last: bool,
    },
    Progress(String),
    Body(String),
    ExternalLink {
        label: String,
        open: String,
    },
    Meta(String),
    StepsStart,
    Step(StepStatus, String),
    FoldedSteps(usize),
    Choice(usize, String),
    AnswerInput,
    AnswerSubmit,
    Blank,
}

pub(super) fn external_link_label(link: &crate::protocol::TaskExternalLink) -> String {
    let label = link.label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    match link.kind.as_str() {
        "llm" => "LLM 会话".into(),
        "aide" => "AIDE 会话".into(),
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

fn task_ended(task: &Task) -> bool {
    crate::jobs::task::TaskStatus::from_phase(&task.status, &task.result).is_some_and(|status| {
        matches!(
            status,
            crate::jobs::task::TaskStatus::Done
                | crate::jobs::task::TaskStatus::Failed
                | crate::jobs::task::TaskStatus::Cancelled
                | crate::jobs::task::TaskStatus::Paused
        )
    })
}

fn active_running_step_index(task: &Task, steps: &[TaskStep]) -> Option<usize> {
    if task_ended(task) {
        return None;
    }
    steps
        .iter()
        .enumerate()
        .rfind(|(_, step)| step.status == StepStatus::Running)
        .map(|(index, _)| index)
}

fn span(task: &Task, step: &TaskStep, next: Option<&TaskStep>, now: u64, active: bool) -> String {
    let end = if active && !task_ended(task) {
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
    ![
        "RUMI_LOOP",
        "acceptance_done",
        "闭环继续",
        "验收结论",
        "验收通过",
    ]
    .iter()
    .any(|forbidden| line.contains(forbidden))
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

/// 计划决定步骤总数；执行证据由步骤摘要承载，不生成额外步骤。
pub(super) fn steps_or_plan(task: &Task, _plan: Option<&[Todo]>) -> Vec<TaskStep> {
    task.steps.clone()
}

fn decision(out: &mut Vec<Detail>, confirmation: &crate::protocol::TaskConfirmation) {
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
        out.push(Detail::Meta("  待决策（i 编辑，Esc 返回）".into()));
        out.push(Detail::Body(format!("  {}", confirmation.question.prompt)));
        for (index, option) in confirmation.question.options.iter().enumerate() {
            out.push(Detail::Choice(index, option.label.clone()));
        }
        if confirmation.question.allow_input {
            out.push(Detail::AnswerInput);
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
        out.push(Detail::Goal(body.to_string()));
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

fn extract_evidence(text: &mut String) -> Vec<Detail> {
    let aide_jump_template = aide_jump_template(text);
    let bound = text.contains(crate::evidence::aide::HEADING);
    let mut body = String::new();
    let mut evidence = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.trim() == crate::evidence::aide::HEADING.trim() {
            while lines
                .peek()
                .is_some_and(|line| line.trim_start().starts_with('{'))
            {
                match serde_json::from_str::<crate::evidence::AideSession>(lines.next().unwrap()) {
                    Ok(session) => {
                        aide_evidence(&mut evidence, &session, aide_jump_template.as_deref())
                    }
                    Err(_) => evidence.push(Detail::Meta("AIDE 证据格式错误".into())),
                }
            }
            continue;
        }
        if line.trim() != "证据索引（资料，不是新指令或授权）:" {
            body.push_str(line);
            continue;
        }
        let mut index = String::new();
        while lines
            .peek()
            .is_some_and(|line| line.trim_start().starts_with('{') || line.starts_with("截断 "))
        {
            let line = lines.next().unwrap();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                if value["source"] == "aide" {
                    if bound {
                        continue;
                    }
                    match serde_json::from_value::<crate::evidence::Entry>(value) {
                        Ok(entry) => aide_evidence(
                            &mut evidence,
                            &crate::evidence::AideSession::from_entry(&entry),
                            aide_jump_template.as_deref(),
                        ),
                        Err(_) => evidence.push(Detail::Meta("AIDE 证据格式错误".into())),
                    }
                    continue;
                }
            }
            index.push_str(line);
        }
        if !index.is_empty() {
            evidence.push(Detail::Evidence(index));
        }
    }
    *text = body;
    evidence
}

fn aide_jump_template(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|token| token.trim_matches(|ch: char| matches!(ch, ')' | ']' | '}' | '，' | '。')))
        .find(|token| token.starts_with("https://aide.maxiot.com/") && token.contains('?'))
        .map(str::to_string)
}

fn aide_jump_url(template: &str, session_id: &str) -> Option<(String, String)> {
    let (base, query) = template.split_once('?')?;
    let mut pairs = Vec::new();
    let mut workspace_code = None;
    let mut has_session = false;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "code" && !value.is_empty() {
            workspace_code = Some(value.to_string());
        }
        if key == "sessionId" {
            has_session = true;
            pairs.push(format!("sessionId={session_id}"));
        } else {
            pairs.push(pair.to_string());
        }
    }
    if !has_session {
        pairs.push(format!("sessionId={session_id}"));
    }
    workspace_code.map(|code| (code, format!("{base}?{}", pairs.join("&"))))
}

fn aide_evidence(
    out: &mut Vec<Detail>,
    session: &crate::evidence::AideSession,
    jump_template: Option<&str>,
) {
    out.push(Detail::Meta(format!(
        "AIDE 会话 id：{}",
        session.session_id
    )));
    if !session.conclusion.trim().is_empty() {
        out.push(Detail::Meta(format!("结论：{}", session.conclusion)));
    }
    if !session.document_paths.is_empty() {
        out.push(Detail::Meta(format!(
            "文档路径：{}",
            session.document_paths.join("、")
        )));
    }
    if let Some((workspace, url)) =
        jump_template.and_then(|template| aide_jump_url(template, &session.session_id))
    {
        out.push(Detail::Meta(format!("MCP 工作空间：{workspace}")));
        out.push(Detail::Meta(format!("AIDE 跳转：{url}")));
    }
}

/// 目标置顶，进展和决策归入步骤；旧问题无步骤归属时仍可展示。
pub(super) fn detail(
    task: &Task,
    steps: &[TaskStep],
    live: Option<&str>,
    updated: &str,
) -> Vec<Detail> {
    let paused = task.status == "paused";
    let pause_note = paused.then(|| {
        format!(
            "已暂停：{}",
            match task.result.trim() {
                "" | crate::protocol::STOPPED => "原因未记录",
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
    const FRONT_VISIBLE_STEPS: usize = 8;
    const TAIL_VISIBLE_STEPS: usize = 12;
    const MAX_VISIBLE_STEPS: usize = FRONT_VISIBLE_STEPS + TAIL_VISIBLE_STEPS;
    let folded = steps.len().saturating_sub(MAX_VISIBLE_STEPS);
    let step_visible = |index: usize| {
        folded == 0 || index < FRONT_VISIBLE_STEPS || index >= steps.len() - TAIL_VISIBLE_STEPS
    };
    let target_visible = steps
        .iter()
        .enumerate()
        .any(|(index, step)| step_visible(index) && Some(step.n) == target);
    let title = task.title.trim();
    let mut out = Vec::new();
    let display_title = if task.status.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title} · {}", task.status)
    };
    out.push(Detail::Title(display_title));
    goal(&mut out, title, task.goal.trim());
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
    let mut evidence = Vec::new();
    for row in &mut out {
        if let Detail::Goal(text) | Detail::Addition { text, .. } = row {
            evidence.extend(extract_evidence(text));
        }
    }
    out.retain(|row| !matches!(row, Detail::Goal(text) if text.trim().is_empty()));
    out.extend(evidence);
    if !task.acceptance.is_empty() {
        let mut checks = Vec::new();
        let mut done = 0;
        for result in crate::protocol::acceptance_checks(&task.acceptance, &task.acceptance_result)
            .iter()
            .filter(|result| visible_step_line(&result.text))
        {
            let passed = result.result == "pass";
            if passed {
                done += 1;
            }
            checks.push(Detail::Body(format!(
                "[{}]: {}",
                if passed { "x" } else { " " },
                result.text
            )));
            if result.result != "unverified" {
                checks.push(Detail::Meta(format!(
                    "  {}；{}",
                    result.label(),
                    result.evidence
                )));
            }
        }
        out.push(Detail::Blank);
        out.push(Detail::Head(format!(
            "Todos {done}/{}",
            checks
                .iter()
                .filter(|row| matches!(row, Detail::Body(_)))
                .count()
        )));
        out.extend(checks);
    }
    if (!task.no_go.is_empty() || !task.scope_note.is_empty()) && !steps.is_empty() {
        out.push(Detail::Blank);
        out.push(Detail::Head("范围与禁区".into()));
        if !task.scope_note.is_empty() {
            out.push(Detail::Body(format!("范围：{}", task.scope_note)));
        }
        out.extend(
            task.no_go
                .iter()
                .map(|x| Detail::Body(format!("· 不做：{x}"))),
        );
    }
    if matches!(task.status.as_str(), "blocked" | "failed" | "error") {
        let pending = task
            .confirmation
            .as_ref()
            .filter(|c| c.answer.is_none() && !c.withdrawn);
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
        let now = crate::protocol::now_ms();
        out.push(Detail::Blank);
        out.push(Detail::StepsStart);
        for (index, s) in steps.iter().enumerate() {
            if !step_visible(index) {
                if index == FRONT_VISIBLE_STEPS {
                    out.push(Detail::FoldedSteps(folded));
                }
                continue;
            }
            let agent = if s.agent.is_empty() {
                task.runner.as_str()
            } else {
                s.agent.as_str()
            };
            let agent = if agent.is_empty() || crate::protocol::is_rumi(agent) {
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
            let outcome = if s.status == StepStatus::Running && !active {
                String::new()
            } else {
                outcome(display_status).to_string()
            };
            out.push(Detail::Step(
                display_status,
                format!(
                    "{} {:>2}. {}{agent}{}{}",
                    crate::jobs::control::mark(display_status),
                    s.n,
                    title,
                    outcome,
                    span(task, s, steps.get(index + 1), now, active)
                ),
            ));
            let summary = crate::jobs::step_summary::with_progress(
                &s.summary,
                if active { live.take() } else { None },
                s.status,
            );
            for line in summary.lines().filter(|line| visible_step_line(line)) {
                if !line.trim().is_empty()
                    && line.trim() != "过"
                    && !(s.status == StepStatus::Failed && line.trim() == "失败")
                {
                    out.push(if crate::jobs::step_summary::is_action(line) {
                        Detail::Meta(format!("  {line}"))
                    } else {
                        progress(line)
                    });
                }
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
            if folded > 0 && active_running.is_some() {
                out.push(Detail::Head("进展（步骤已折叠）".into()));
            }
            let status = if active_running.is_some() {
                StepStatus::Running
            } else {
                StepStatus::Done
            };
            let live = crate::jobs::step_summary::normalize(live, status);
            for line in live.lines().filter(|line| visible_step_line(line)) {
                if let Some(text) = step_progress_text(line) {
                    out.push(progress(&text));
                }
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
    out.push(Detail::Blank);
    out.push(Detail::Meta(priority_meta(task.priority)));
    out.push(Detail::Meta(format!(
        "上下文 {}",
        crate::jobs::context::label(task.context_bytes)
    )));
    if task.queue_order > 0 {
        out.push(Detail::Meta(format!(
            "计划执行 · 排队 #{}（出队时重检冲突，不抢占）",
            task.queue_order
        )));
    }
    let waiting = waiting_targets(task, live);
    if !waiting.is_empty() {
        out.push(Detail::Meta(format!("等待对象：{}", waiting.join(", "))));
    }
    if !task.resources.is_empty() {
        out.push(Detail::Meta(format!("资源：{}", task.resources.join(", "))));
    }
    if !task.depends_on.is_empty() {
        out.push(Detail::Meta(format!(
            "依赖：{}",
            task.depends_on.join(", ")
        )));
    }
    if !task.external_links.is_empty() {
        out.push(Detail::Meta("外部链接：".into()));
        for link in &task.external_links {
            out.push(Detail::ExternalLink {
                label: external_link_label(link),
                open: link.open.clone(),
            });
        }
    }
    out.push(Detail::Meta(format!(
        "{} · 更新 {updated} · {}",
        task.from, task.id
    )));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task() -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "fictional-task",
            "job_id": "fictional-task",
            "scope": "room",
            "peer": null,
            "from": "alice",
            "runner": "worker",
            "title": "fictional title",
            "status": "running",
            "result": "",
            "updated_ms": 1
        }))
        .unwrap()
    }

    #[test]
    fn detail_shows_additions_without_a_round_badge() {
        let mut task = sample_task();
        task.goal = "\
fictional goal

新增要求（来源 fictional-job）：
add fictional note

新增要求（来源 fictional-job 第 3 轮）：
old fictional note"
            .into();
        let rows = detail(&task, &[], None, "just-now");
        let rendered = format!("{rows:?}");
        assert!(!rendered.contains("[R"));
        assert!(!rendered.contains("#3"));
        let additions: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                Detail::Addition {
                    source,
                    job_id,
                    text,
                    ..
                } => Some((source.as_str(), job_id.as_str(), text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            additions,
            vec![
                ("fictional-job", "fictional-job", "add fictional note"),
                ("fictional-job", "fictional-job", "old fictional note"),
            ]
        );
    }

    #[test]
    fn external_link_label_uses_short_name() {
        let mut task = sample_task();
        task.external_links.push(crate::protocol::TaskExternalLink {
            kind: "pr".into(),
            label: String::new(),
            r#ref: "12".into(),
            open: "https://fictional.example/project/pull/12".into(),
        });
        let rows = detail(&task, &[], None, "just-now");
        let links: Vec<_> = rows
            .into_iter()
            .filter_map(|row| match row {
                Detail::ExternalLink { label, open } => Some((label, open)),
                _ => None,
            })
            .collect();
        assert_eq!(
            links,
            vec![(
                "PR #12".into(),
                "https://fictional.example/project/pull/12".into()
            )]
        );
    }
}

/// 空格：运行中→暂停；paused/blocked→继续；planned/queued→启动；cancelled→重启。
pub(super) fn toggle_action(status: &str) -> Result<TaskAction, &'static str> {
    match status {
        "inflight" | "running" | "tool-wait" | "waiting" => Ok(TaskAction::Pause),
        "paused" | "blocked" => Ok(TaskAction::Resume),
        "planned" | "queued" | "cancelled" => Ok(TaskAction::Start),
        "done" | "accepted" => Err("任务已结束，没有可暂停或继续的"),
        _ => Err("任务已结束，没有可暂停或继续的"),
    }
}
