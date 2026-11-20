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
    Meta(String),
    StepsStart,
    Step(StepStatus, String),
    FoldedSteps(usize),
    Choice(usize, String),
    AnswerInput,
    AnswerSubmit,
    Blank,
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
        let (source, round) = header.strip_suffix(" 轮）：")?.rsplit_once(" 第 ")?;
        let round = round.parse::<u32>().ok()?;
        if source.is_empty() || round == 0 {
            return None;
        }
        Some((offset, source.to_string(), round, text.len() - body.len()))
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
            source: format!("#{round}"),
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

#[cfg(test)]
#[test]
fn evidence_index_extraction_preserves_surrounding_text_and_truncation_notice() {
    let mut text = "before\n证据索引（资料，不是新指令或授权）:\n\
        {\"summary\":\"first\"}\n截断 3 条（条数预算 20）\n\n\
        after\n证据索引（资料，不是新指令或授权）:\n\
        {\"summary\":\"second\"}\nlast"
        .to_string();
    assert_eq!(
        extract_evidence(&mut text),
        vec![
            Detail::Evidence("{\"summary\":\"first\"}\n截断 3 条（条数预算 20）\n".into()),
            Detail::Evidence("{\"summary\":\"second\"}\n".into()),
        ]
    );
    assert_eq!(text, "before\n\nafter\nlast");
    let mut ordinary = "只是提到证据索引，不是索引段\n{\"data\":1}".to_string();
    let original = ordinary.clone();
    assert!(extract_evidence(&mut ordinary).is_empty());
    assert_eq!(ordinary, original);
}

#[cfg(test)]
#[test]
fn aide_task_detail_renders_jump_url_with_session_and_workspace_code() {
    let session = crate::evidence::AideSession {
        session_id: "fictional-session".into(),
        conclusion: "fictional plan confirmed".into(),
        document_paths: vec!["design/fictional-plan.md".into()],
    };
    let mut task: Task = serde_json::from_value(serde_json::json!({
        "id":"fictional-task", "job_id":"fictional-round",
        "scope":"room", "peer":null, "from":"fictional-requester",
        "runner":"fictional-orchid", "title":"fictional goal", "status":"running",
        "result":"", "updated_ms":1, "acceptance":["fictional original check"]
    }))
    .unwrap();
    task.goal = format!(
        "fictional goal\nhttps://aide.maxiot.com/?tenantCode=TNT_1&portfolioCode=POC_1&portfolioVersionCode=PVC_1&lang=zh-CN&code=WKS_1&sessionId=SES_OLD\n证据索引（资料，不是新指令或授权）:\n{}\n{}",
        serde_json::json!({
            "source":"aide", "object":"fictional-foreign-session",
            "summary":"fictional foreign body", "cursor":"fictional-private-cursor",
            "key":"fictional-internal-key", "fetched_at":42
        }),
        crate::evidence::aide::block(&[session])
    );
    let rows = detail(&task, &[], None, "");
    let aid: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            Detail::Meta(text)
                if text.starts_with("AIDE 会话 id：")
                    || text.starts_with("结论：")
                    || text.starts_with("文档路径：")
                    || text.starts_with("MCP 工作空间：")
                    || text.starts_with("AIDE 跳转：") =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        aid,
        [
            "AIDE 会话 id：fictional-session",
            "结论：fictional plan confirmed",
            "文档路径：design/fictional-plan.md",
            "MCP 工作空间：WKS_1",
            "AIDE 跳转：https://aide.maxiot.com/?tenantCode=TNT_1&portfolioCode=POC_1&portfolioVersionCode=PVC_1&lang=zh-CN&code=WKS_1&sessionId=fictional-session"
        ]
    );
    let rendered = format!("{rows:?}");
    for private in [
        "fictional-foreign-session",
        "fictional foreign body",
        "fictional-private-cursor",
        "fictional-internal-key",
    ] {
        assert!(!rendered.contains(private), "{rendered}");
    }
    assert!(rows.contains(&Detail::Head("Todos 0/1".into())));
    assert!(task.acceptance_result.is_empty());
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
    if let Some(iteration) = task.iteration {
        out.push(Detail::Head(format!("[R{}]", iteration.current)));
    }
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
                source: format!("#{round}"),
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
            out.push(Detail::Body(format!(
                "  [{}] {} ({}) -> {}",
                link.kind, link.label, link.r#ref, link.open
            )));
        }
    }
    out.push(Detail::Meta(format!(
        "{} · 更新 {updated} · {}",
        task.from, task.id
    )));
    out
}

/// 详情页按状态可用的操作。运行中：暂停；paused/blocked：继续；
/// planned/queued：启动；cancelled：显式重启；其他已结束：无。
#[cfg(test)]
pub(super) fn actions(status: &str) -> Vec<(TaskAction, &'static str)> {
    match status {
        "inflight" | "running" | "tool-wait" | "waiting" => vec![(TaskAction::Pause, "暂停 ␣")],
        "paused" | "blocked" => vec![(TaskAction::Resume, "继续 ␣")],
        "planned" | "queued" => vec![(TaskAction::Start, "启动 ␣")],
        "cancelled" => vec![(TaskAction::Start, "重启 ␣")],
        _ => Vec::new(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TodoStatus;

    fn task() -> Task {
        Task {
            id: "task".into(),
            job_id: "job".into(),
            jobs: Vec::new(),
            scope: crate::protocol::Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: "goal".into(),
            status: "inflight".into(),
            result: String::new(),
            created_ms: 0,
            updated_ms: 0,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: String::new(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
            iteration: None,
        }
    }

    #[test]
    fn task_detail_omits_execution_full_text_and_preserves_logs() {
        use ratatui::{backend::TestBackend, Terminal};

        if !crate::test_util::isolated(
            "client::tui::task_view::tests::task_detail_omits_execution_full_text_and_preserves_logs",
        ) {
            return;
        }
        let data = crate::test_util::scratch();
        crate::set_data(data.clone());
        assert_eq!(crate::data_dir(), Some(data.as_path()));
        let log_dir = data.join("log/t");
        std::fs::create_dir_all(&log_dir).unwrap();
        let mut task = task();
        task.jobs = vec!["earlier-round".into(), task.job_id.clone()];
        task.goal = "visible task goal".into();
        task.acceptance = vec!["visible original check".into()];
        let raw = "private execution transcript\nsecond raw line";
        let logs = [
            log_dir.join("earlier-round"),
            log_dir.join(&task.job_id),
            log_dir.join(format!("2026-11-10-{}", task.job_id)),
        ];
        for path in &logs {
            std::fs::write(path, raw).unwrap();
        }

        for status in ["inflight", "tool-wait", "paused", "blocked", "done"] {
            task.status = status.into();
            task.result = "visible status reason".into();
            let before = serde_json::to_value(&task).unwrap();
            let rows = detail(&task, &[], Some("visible live progress"), "now");
            let details = format!("{rows:?}");
            for hidden in [
                "执行全文",
                "private execution transcript",
                "second raw line",
            ] {
                assert!(!details.contains(hidden), "{status}: {details}");
            }
            assert!(rows.contains(&Detail::Goal(task.goal.clone())));
            assert!(rows.contains(&Detail::Body("[ ]: visible original check".into())));
            assert!(rows.contains(&Detail::Meta(priority_meta(task.priority))));
            assert!(details.contains(if status == "paused" {
                "visible status reason"
            } else {
                "visible live progress"
            }));
            assert_eq!(serde_json::to_value(&task).unwrap(), before);

            let mut ui = super::super::tests::sample();
            ui.tasks.sync(vec![task.clone()]);
            super::super::tasks::open_task(&mut ui, &task.id);
            let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let rendered = super::super::tests::frame_text(&terminal);
            for hidden in [
                "执行全文",
                "private execution transcript",
                "second raw line",
            ] {
                assert!(!rendered.contains(hidden), "{status}: {rendered}");
            }
            assert!(rendered.contains("visible task goal"), "{rendered}");
            assert!(rendered.contains("visible original check"), "{rendered}");
        }

        for path in logs {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(&log_dir).unwrap();
        std::fs::remove_dir(data.join("log")).unwrap();
        std::fs::remove_dir(data).unwrap();
    }

    #[test]
    fn scheduling_resources_and_dependencies_survive_snapshot_and_render() {
        let mut task = task();
        task.status = "queued".into();
        task.resources = vec!["file:/repo/src/lib.rs".into(), "device:fixture".into()];
        task.depends_on = vec!["upstream".into()];
        let mut json = serde_json::to_value(&task).unwrap();
        let decoded: Task = serde_json::from_value(json.clone()).unwrap();
        let details = detail(
            &decoded,
            &[],
            Some("排队：等待设备 fiction-indigo（执行者 ...）"),
            "",
        );
        assert!(
            details.iter().any(|line| matches!(line, Detail::Meta(text)
            if text == "等待对象：device:fixture, file:/repo/src/lib.rs, 等待设备 fiction-indigo"))
        );
        assert!(details.iter().any(|line| matches!(line, Detail::Meta(text)
            if text == "资源：file:/repo/src/lib.rs, device:fixture")));
        assert!(details.iter().any(|line| matches!(line, Detail::Meta(text)
            if text == "依赖：upstream")));
        json.as_object_mut().unwrap().remove("depends_on");
        let legacy: Task = serde_json::from_value(json).unwrap();
        assert!(legacy.depends_on.is_empty());
    }

    #[test]
    fn running_precedes_pending_with_stable_group_counts_and_task_rows() {
        let statuses = [
            "blocked",
            "inflight",
            "running",
            "tool-wait",
            "waiting",
            "queued",
            "planned",
            "scheduled",
            "paused",
            "cancelled",
            "accepted",
            "error",
        ];
        let groups: Vec<_> = statuses.iter().map(|status| group(status)).collect();
        assert_eq!(groups, [0, 1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3]);
        assert_eq!(GROUPS, ["待决", "运行中", "待开始", "已结束"]);
        let (rows, at) = list_rows(&statuses);
        let headers: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                ListRow::Header(name) => Some(*name),
                _ => None,
            })
            .collect();
        assert_eq!(headers, GROUPS);
        assert_eq!(at, [1, 4, 5, 6, 7, 10, 11, 12, 13, 14, 17, 18]);
        for (index, row) in at.iter().enumerate() {
            assert_eq!(rows[*row], ListRow::Task(index));
        }
    }

    fn steps() -> Vec<TaskStep> {
        (1..=3)
            .map(|n| TaskStep {
                n,
                title: format!("step-{n}"),
                ..TaskStep::default()
            })
            .collect()
    }

    #[test]
    fn step_progress_text_uses_reading_verb_and_optional_filename() {
        assert_eq!(
            step_progress_text("当前：读取文件 prompt.rs"),
            Some("读取 prompt.rs".into())
        );
        assert_eq!(
            step_progress_text("当前：读文 文件"),
            Some("读取 文件".into())
        );
        assert_eq!(step_progress_text("当前：读取"), Some("读取 文件".into()));
        assert_eq!(
            step_progress_text("当前：修改文件 src/main.rs"),
            Some("修改 main.rs".into())
        );
        assert_eq!(
            step_progress_text("当前：执行命令 cargo test"),
            Some("执行 cargo test".into())
        );
        assert_eq!(step_progress_text("当前：执行"), Some("执行 命令".into()));
        assert_eq!(
            step_progress_text("当前：执行 执行"),
            Some("执行 命令".into())
        );
        assert_eq!(step_progress_text("当前：调用"), Some("调用 工具".into()));
        assert_eq!(
            step_progress_text("当前：调用 调用"),
            Some("调用 工具".into())
        );
        assert_eq!(
            step_progress_text("当前：调用工具"),
            Some("调用 工具".into())
        );
        assert_eq!(
            step_progress_text("当前：检测测试 cargo test"),
            Some("测试 cargo test".into())
        );
        assert_eq!(
            step_progress_text("当前：检索"),
            Some("检索 1 个关键词".into())
        );
        assert_eq!(
            step_progress_text("当前：检索 检索"),
            Some("检索 1 个关键词".into())
        );
    }

    #[test]
    fn step_titles_follow_the_same_normalization_rules() {
        let mut task = task();
        task.steps = vec![TaskStep {
            n: 1,
            title: "执行命令 cargo test".into(),
            status: StepStatus::Running,
            ..TaskStep::default()
        }];
        let rows = detail(&task, &steps_or_plan(&task, None), None, "");
        assert!(rows.iter().any(|row| {
            matches!(
                row,
                Detail::Step(StepStatus::Running, text) if text.contains("执行 cargo test")
            )
        }));
    }

    #[test]
    fn folded_steps_preserve_boundaries_original_numbers_statuses_and_data() {
        for count in [0, 1, 19, 20, 21, 22, 100, 1000] {
            let mut task = task();
            task.steps = (0..count)
                .map(|index| TaskStep {
                    n: 10 + index * 2,
                    title: format!("step-{index}"),
                    status: match index % 5 {
                        0 => StepStatus::Done,
                        1 if index + 5 >= count => StepStatus::Running,
                        1 => StepStatus::Done,
                        2 => StepStatus::Pending,
                        3 => StepStatus::Failed,
                        _ => StepStatus::Skipped,
                    },
                    ..Default::default()
                })
                .collect();
            let before = task.clone();
            let rows = detail(&task, &steps_or_plan(&task, None), None, "");
            let shown: Vec<_> = rows
                .iter()
                .filter_map(|row| match row {
                    Detail::Step(status, text) => Some((*status, text.clone())),
                    _ => None,
                })
                .collect();
            let expected: Vec<_> = task
                .steps
                .iter()
                .enumerate()
                .filter(|(index, _)| count <= 20 || *index < 8 || *index >= count as usize - 12)
                .map(|(_, step)| {
                    (
                        step.status,
                        format!(
                            "{} {:>2}. {}  worker{}",
                            crate::jobs::control::mark(step.status),
                            step.n,
                            step.title,
                            outcome(step.status)
                        ),
                    )
                })
                .collect();
            assert_eq!(shown, expected, "count={count}");
            let gaps: Vec<_> = rows
                .iter()
                .filter_map(|row| match row {
                    Detail::FoldedSteps(count) => Some(*count),
                    _ => None,
                })
                .collect();
            assert_eq!(
                gaps,
                if count > 20 {
                    vec![count as usize - 20]
                } else {
                    vec![]
                }
            );
            if count > 20 {
                let gap = rows
                    .iter()
                    .position(|row| matches!(row, Detail::FoldedSteps(_)))
                    .unwrap();
                assert_eq!(
                    rows[..gap]
                        .iter()
                        .filter(|row| matches!(row, Detail::Step(..)))
                        .count(),
                    8
                );
                assert_eq!(
                    rows[gap + 1..]
                        .iter()
                        .filter(|row| matches!(row, Detail::Step(..)))
                        .count(),
                    12
                );
            }
            assert_eq!(task, before);
        }
    }

    #[test]
    fn folded_steps_keep_hidden_running_progress_without_terminal_prose() {
        let mut task = task();
        task.steps = (1..=30)
            .map(|n| TaskStep {
                n,
                title: format!("step-{n}"),
                status: if n == 16 {
                    StepStatus::Running
                } else {
                    StepStatus::Done
                },
                ..Default::default()
            })
            .collect();
        task.cursor = 16;
        let rows = detail(&task, &task.steps, Some("实时进度"), "");
        assert!(rows.contains(&Detail::Head("进展（步骤已折叠）".into())));
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row, Detail::Progress(_)))
                .count(),
            1
        );
        task.status = "blocked".into();
        task.result = "保留最近结果".into();
        let rows = detail(&task, &task.steps, None, "");
        assert!(rows.contains(&Detail::Head("阻塞：保留最近结果".into())));
    }

    #[test]
    fn step_numbers_are_two_columns_and_rumi_is_not_repeated() {
        let mut task = task();
        task.runner = "rumi-bot".into();
        let steps: Vec<_> = [1, 9, 10, 99, 100]
            .into_iter()
            .map(|n| TaskStep {
                n,
                title: "执行".into(),
                agent: "rumi-bot".into(),
                ..Default::default()
            })
            .collect();
        let rows = detail(&task, &steps, None, "");
        for n in [1, 9, 10, 99, 100] {
            assert!(rows.contains(&Detail::Step(
                StepStatus::Pending,
                format!("○ {n:>2}. 执行 命令")
            )));
        }
        assert!(!format!("{rows:?}").contains("rumi-bot"));
    }

    #[test]
    fn elapsed_only_appears_above_sixty_seconds_with_correct_end_timestamp() {
        let mut inflight = task();
        inflight.updated_ms = 80_000;
        for elapsed in [0, 59_000, 60_000, 60_001, 61_000, 75_000] {
            for ended_ms in [0, 1_000 + elapsed] {
                let step = TaskStep {
                    status: StepStatus::Running,
                    started_ms: 1_000,
                    ended_ms,
                    ..Default::default()
                };
                let expected = if elapsed > 60_000 {
                    format!(" · {} s", elapsed / 1000)
                } else {
                    String::new()
                };
                assert_eq!(
                    span(&inflight, &step, None, 1_000 + elapsed, true),
                    expected
                );
            }
        }
        assert_eq!(
            span(&inflight, &TaskStep::default(), None, u64::MAX, false),
            ""
        );
        assert_eq!(
            span(
                &inflight,
                &TaskStep {
                    status: StepStatus::Done,
                    started_ms: 1_000,
                    ended_ms: 0,
                    ..Default::default()
                },
                Some(&TaskStep {
                    started_ms: 70_000,
                    ..Default::default()
                }),
                u64::MAX,
                false
            ),
            " · 69 s"
        );
        assert_eq!(
            span(
                &inflight,
                &TaskStep {
                    started_ms: 100,
                    ended_ms: 50,
                    ..Default::default()
                },
                None,
                100,
                false
            ),
            ""
        );
        let mut terminal = task();
        terminal.status = "done".into();
        terminal.updated_ms = 71_000;
        assert_eq!(
            span(
                &terminal,
                &TaskStep {
                    status: StepStatus::Running,
                    started_ms: 1_000,
                    ended_ms: 0,
                    ..Default::default()
                },
                None,
                u64::MAX,
                true
            ),
            " · 70 s"
        );
        let mut no_fallback = task();
        no_fallback.updated_ms = 0;
        assert_eq!(
            span(
                &no_fallback,
                &TaskStep {
                    status: StepStatus::Done,
                    started_ms: 1_000,
                    ended_ms: 0,
                    ..Default::default()
                },
                None,
                u64::MAX,
                false
            ),
            ""
        );
    }

    #[test]
    fn only_latest_running_step_keeps_live_status_and_timer() {
        let mut task = task();
        task.updated_ms = 120_000;
        let mut steps = steps();
        steps[0].status = StepStatus::Running;
        steps[0].started_ms = 1_000;
        steps[1].status = StepStatus::Running;
        steps[1].started_ms = 70_000;
        let rows = detail(&task, &steps, Some("working"), "now");
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row, Detail::Step(StepStatus::Running, _)))
                .count(),
            1
        );
        assert!(rows.iter().any(|row| {
            matches!(
                row,
                Detail::Step(StepStatus::Done, text)
                    if text.contains("step-1") && text.contains("69 s")
            )
        }));
        assert_eq!(
            rows.iter()
                .filter(|row| **row == Detail::Progress("  working".into()))
                .count(),
            1
        );
    }

    #[test]
    fn checkboxes_require_one_matching_pass_with_evidence_not_finished_steps() {
        let mut task = task();
        task.goal = "完整目标".into();
        task.acceptance = vec!["正向".into(), "反向".into()];
        let mut steps = steps();
        steps
            .iter_mut()
            .for_each(|step| step.status = StepStatus::Done);
        for (result, evidence, checked) in [
            ("pass", "test:42", true),
            ("pass", " ", false),
            ("fail", "test:42", false),
            ("unverified", "", false),
        ] {
            task.acceptance_result = vec![crate::protocol::AcceptanceResult {
                text: "正向".into(),
                result: result.into(),
                evidence: evidence.into(),
                step: 1,
            }];
            let rows = detail(&task, &steps, None, "");
            assert_eq!(rows[1], Detail::Blank);
            let goal = rows
                .iter()
                .position(|row| matches!(row, Detail::Goal(..)))
                .unwrap();
            let checks = rows
                .iter()
                .position(|row| *row == Detail::Head(format!("Todos {}/2", usize::from(checked))))
                .unwrap();
            let first_step = rows
                .iter()
                .position(|row| matches!(row, Detail::Step(..)))
                .unwrap();
            assert!(goal < checks && checks < first_step);
            assert!(rows.contains(&Detail::Body(format!(
                "[{}]: 正向",
                if checked { "x" } else { " " }
            ))));
            assert!(rows.contains(&Detail::Body("[ ]: 反向".into())));
            let check =
                crate::protocol::acceptance_checks(&task.acceptance, &task.acceptance_result)
                    .remove(0);
            if check.result == "unverified" {
                assert!(!rows.contains(&Detail::Meta(format!(
                    "  {}；{}",
                    check.label(),
                    check.evidence
                ))));
            } else {
                assert!(rows.contains(&Detail::Meta(format!(
                    "  {}；{}",
                    check.label(),
                    check.evidence
                ))));
            }
        }
        task.acceptance_result
            .push(task.acceptance_result[0].clone());
        let rows = detail(&task, &[], None, "");
        assert!(rows.contains(&Detail::Body("[ ]: 正向".into())));
        assert!(rows.contains(&Detail::Head("Todos 0/2".into())));
        task.acceptance_result.clear();
        assert!(detail(&task, &steps, None, "").contains(&Detail::Body("[ ]: 正向".into())));
    }

    #[test]
    fn todos_count_only_visible_checks_and_follow_result_updates() {
        let mut task = task();
        assert!(!detail(&task, &[], None, "")
            .iter()
            .any(|row| matches!(row, Detail::Head(text) if text.starts_with("Todos "))));
        task.acceptance = vec!["first".into(), "second".into(), "acceptance_done".into()];
        for (text, expected) in [
            ("acceptance_done", "Todos 0/2"),
            ("first", "Todos 1/2"),
            ("second", "Todos 2/2"),
        ] {
            task.acceptance_result
                .push(crate::protocol::AcceptanceResult {
                    text: text.into(),
                    result: "pass".into(),
                    evidence: "recorded evidence".into(),
                    step: 0,
                });
            let rows = detail(&task, &[], None, "");
            assert!(rows.contains(&Detail::Head(expected.into())), "{rows:?}");
            assert!(!rows
                .iter()
                .any(|row| matches!(row, Detail::Body(text) if text.contains("acceptance_done"))));
        }
        task.acceptance_result
            .push(task.acceptance_result.last().unwrap().clone());
        assert!(detail(&task, &[], None, "").contains(&Detail::Head("Todos 1/2".into())));
        task.acceptance_result.clear();
        assert!(detail(&task, &[], None, "").contains(&Detail::Head("Todos 0/2".into())));
        task.acceptance = vec!["acceptance_done".into()];
        assert!(detail(&task, &[], None, "").contains(&Detail::Head("Todos 0/0".into())));
    }

    #[test]
    fn step_summary_hides_pass_word_without_changing_content_or_status() {
        let task = task();
        for status in [
            StepStatus::Done,
            StepStatus::Running,
            StepStatus::Pending,
            StepStatus::Failed,
            StepStatus::Skipped,
        ] {
            for summary in ["过", " 过\n"] {
                let steps = vec![TaskStep {
                    n: 1,
                    title: "检查通过路径".into(),
                    status,
                    summary: summary.into(),
                    ..TaskStep::default()
                }];
                let rows = detail(&task, &steps, None, "");
                assert!(rows.contains(&Detail::Step(
                    status,
                    format!(
                        "{}  1. 检查通过路径  worker{}",
                        crate::jobs::control::mark(status),
                        outcome(status)
                    ),
                )));
                assert!(!rows.contains(&Detail::Meta(format!("  {summary}"))));
                assert_eq!(steps[0].summary, summary);
            }
        }
    }

    #[test]
    fn step_summary_preserves_meaningful_results_and_live_progress() {
        let task = task();
        for summary in ["检查通过", "失败", "未确认", "过：3 项检查"] {
            let steps = vec![TaskStep {
                n: 1,
                status: StepStatus::Done,
                summary: summary.into(),
                ..TaskStep::default()
            }];
            let rows = detail(&task, &steps, Some("过"), "");
            assert!(rows.contains(&Detail::Progress(format!("  {summary}"))));
            assert!(rows.contains(&Detail::Progress("  过".into())));
        }
    }

    #[test]
    fn failed_step_hides_only_redundant_summary_and_keeps_failure_reasons() {
        let task = task();
        for summary in [
            "失败",
            " 失败\n",
            "检查失败",
            "失败：连接超时",
            "失败\n连接超时",
        ] {
            let steps = vec![TaskStep {
                n: 1,
                title: "检查失败路径".into(),
                status: StepStatus::Failed,
                summary: summary.into(),
                ..TaskStep::default()
            }];
            let rows = detail(&task, &steps, Some("失败"), "");
            assert!(rows.contains(&Detail::Step(
                StepStatus::Failed,
                "✗  1. 检查失败路径  worker · 失败".into(),
            )));
            for line in summary.lines().filter(|line| line.trim() != "失败") {
                assert!(
                    rows.contains(&Detail::Progress(format!("  {line}"))),
                    "{rows:?}"
                );
            }
            assert!(rows.contains(&Detail::Progress("  失败".into())));
            assert_eq!(steps[0].summary, summary);
        }
        for status in [
            StepStatus::Done,
            StepStatus::Running,
            StepStatus::Pending,
            StepStatus::Skipped,
        ] {
            let steps = vec![TaskStep {
                n: 1,
                status,
                summary: "失败".into(),
                ..TaskStep::default()
            }];
            assert!(detail(&task, &steps, None, "").contains(&Detail::Progress("  失败".into())));
        }
    }

    #[test]
    fn failed_step_screen_keeps_identical_visual_state_without_status_summary() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use ratatui::{backend::TestBackend, Terminal};

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                let mut ui = super::super::tests::sample();
                ui.palette = Palette::resolve(theme, level);
                let mut record = task();
                record.from = ui.name.clone();
                record.steps = vec![TaskStep {
                    n: 1,
                    title: "保留正文".into(),
                    status: StepStatus::Failed,
                    ..TaskStep::default()
                }];
                let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
                ui.tasks.sync(vec![record.clone()]);
                super::super::tasks::open_task(&mut ui, "task");
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let baseline = terminal.backend().buffer().clone();
                assert!(super::super::tests::frame_text(&terminal).contains("✗  1. 保留正文"));

                for summary in ["失败", " 失败\n"] {
                    record.steps[0].summary = summary.into();
                    ui.tasks.sync(vec![record.clone()]);
                    super::super::tasks::open_task(&mut ui, "task");
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    assert_eq!(
                        terminal.backend().buffer(),
                        &baseline,
                        "{theme:?} {level:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn task_screen_omits_pass_summary_and_keeps_step_marks() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut ui = super::super::tests::sample();
        let mut task = task();
        task.from = ui.name.clone();
        task.steps = [
            StepStatus::Done,
            StepStatus::Running,
            StepStatus::Pending,
            StepStatus::Failed,
            StepStatus::Skipped,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, status)| TaskStep {
            n: index as u32 + 1,
            title: format!("保留正文-{index}"),
            status,
            summary: if status == StepStatus::Done {
                "过"
            } else {
                "保留摘要"
            }
            .into(),
            ..TaskStep::default()
        })
        .collect();
        ui.tasks.sync(vec![task]);
        super::super::tasks::open_task(&mut ui, "task");
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = super::super::tests::frame_text(&terminal);
        for (index, mark) in ["✓", "●", "○", "✗", "–"].into_iter().enumerate() {
            assert!(
                rendered.contains(&format!("{mark} {:>2}. 保留正文-{index}", index + 1)),
                "{rendered}"
            );
        }
        assert_eq!(rendered.matches(" · 过").count(), 1, "{rendered}");
        assert!(rendered.contains("保留摘要"), "{rendered}");
    }

    #[test]
    fn steps_or_plan_never_promotes_a_plan_to_an_executed_step() {
        let mut task = task();
        task.status = "paused".into();
        assert!(steps_or_plan(&task, None).is_empty());
        task.todos = vec![Todo {
            n: Some(7),
            title: "运行回归用例".into(),
            status: TodoStatus::InProgress,
            ..Todo::default()
        }];
        assert!(steps_or_plan(&task, None).is_empty());
    }

    #[test]
    fn fictional_step_actions_are_single_rows_and_model_summary_stays_verbatim() {
        let mut task = task();
        let prose = "当前：已定位虚构差异，暂不修改。";
        task.steps = vec![TaskStep {
            n: 1,
            title: "核对虚构产物".into(),
            status: StepStatus::Done,
            summary: format!("读取 src/fixture.rs\nview 0s\n#1 · 读取文件 fixture.rs · 过\n正在整理结果中\n{prose}"),
            ..Default::default()
        }];
        let rows = detail(&task, &task.steps, None, "");
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row, Detail::Meta(text) if text.contains("fixture.rs")))
                .count(),
            1
        );
        assert!(rows.contains(&Detail::Meta("  读取 fixture.rs · 过".into())));
        assert!(rows.contains(&Detail::Progress(format!("  {prose}"))));
        assert!(!format!("{rows:?}").contains("#1"));
        assert!(!format!("{rows:?}").contains("正在整理结果中"));
    }

    #[test]
    fn plan_evidence_is_dim_metadata_and_does_not_change_progress_or_leak_controls() {
        let mut task = task();
        task.status = "blocked".into();
        task.steps = steps();
        task.steps[0].status = StepStatus::Done;
        task.steps[1].status = StepStatus::Running;
        task.cursor = 2;
        task.steps[1].summary = [
            "#2 · 修改 fixture.rs · 过",
            "RUMI_LOOP {\"decision\":\"continue\"}",
            "计划变更：+1 步，原因：补充反向用例",
            "acceptance_done",
            "闭环继续",
            "验收结论：通过",
            "cargo test fixture: passed",
        ]
        .join("\n");
        let rows = detail(&task, &steps_or_plan(&task, None), None, "");
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row, Detail::Step(..)))
                .count(),
            3
        );
        assert!(rows.contains(&Detail::Head("阻塞：原因未记录".into())));
        let start = rows
            .iter()
            .position(|row| matches!(row, Detail::Step(StepStatus::Running, _)))
            .unwrap();
        assert_eq!(
            rows[start + 1],
            Detail::Meta("  修改 fixture.rs · 过".into())
        );
        assert_eq!(
            rows[start + 2],
            Detail::Progress("  计划变更：+1 步，原因：补充反向用例".into())
        );
        assert_eq!(
            rows[start + 3],
            Detail::Progress("  cargo test fixture: passed".into())
        );
        let rendered = format!("{rows:?}");
        for forbidden in ["RUMI_LOOP", "acceptance_done", "闭环继续", "验收结论"] {
            assert!(!rendered.contains(forbidden));
        }
    }

    #[test]
    fn detail_uses_shared_title_and_keeps_complete_goal() {
        let mut task = task();
        for title in ["A", "B", "C"] {
            task.title = title.into();
            task.goal = "原始需求\n\n追加要求".into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(rows[0], Detail::Title(format!("{title} · {}", task.status)));
            assert!(rows.contains(&Detail::Goal(task.goal.clone())));
            assert_eq!(
                rows.iter()
                    .filter(|r| **r == Detail::Head("目标".into()))
                    .count(),
                0
            );
            assert!(!rows.contains(&Detail::Head("标题".into())));
        }
        for goal in ["", "C", " C \n"] {
            task.goal = goal.into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(rows[0], Detail::Title(format!("C · {}", task.status)));
            assert!(!rows.iter().any(|row| matches!(row, Detail::Goal(_))));
        }
    }

    #[test]
    fn detail_moves_iteration_to_goal_header_without_changing_task_data() {
        let mut task = task();
        task.goal = "goal\n完整正文".into();
        for current in [1, 9, 10, 40] {
            for total in [None, Some(6)] {
                task.iteration = Some(crate::protocol::TaskIteration {
                    current,
                    total,
                    budget: 1,
                });
                let before = serde_json::to_value(&task).unwrap();
                let rows = detail(&task, &[], None, "");
                assert_eq!(rows[0], Detail::Head(format!("[R{current}]")));
                assert_eq!(
                    rows[1],
                    Detail::Title(format!("{} · {}", task.title, task.status))
                );
                assert!(rows.contains(&Detail::Goal("完整正文".into())));
                assert!(!rows.contains(&Detail::Body(task.iteration.unwrap().label())));
                assert_eq!(serde_json::to_value(&task).unwrap(), before);
            }
        }
    }

    #[test]
    fn goal_deduplicates_only_a_complete_matching_first_line() {
        let mut task = task();
        task.title = "主目标".into();
        for (goal, body) in [
            ("主目标\n\n原始需求\n追加要求", "原始需求\n追加要求"),
            ("主目标 \r\n原始需求", "原始需求"),
            ("主目标的补充说明\n追加要求", "主目标的补充说明\n追加要求"),
            ("不同首行\n主目标\n追加要求", "不同首行\n主目标\n追加要求"),
        ] {
            task.goal = goal.into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(
                rows[0],
                Detail::Title(format!("{} · {}", task.title, task.status))
            );
            assert!(rows.contains(&Detail::Goal(body.into())), "{rows:?}");
        }
        task.title.clear();
        task.goal = "完整正文".into();
        assert!(detail(&task, &[], None, "").contains(&Detail::Goal(task.goal)));
    }

    #[test]
    fn additions_render_as_round_evidence_without_narration() {
        let mut task = task();
        task.title = "主目标".into();
        let original = "主目标\n原始正文";
        let first = format!(
            "{original}\n\n新增要求（来源 job-a 第 1 轮）：\n{original}\n新增输入\n\n保留段落"
        );
        task.goal = format!("{first}\n\n新增要求（来源 job-b 第 2 轮）：\n{first}\n第二次追加");
        task.acceptance = vec!["[来源 job-a 第 1 轮] 已完成第一轮输出摘要".into()];
        let before = task.clone();
        let rows = detail(&task, &steps_or_plan(&task, None), None, "");
        assert_eq!(rows[0], Detail::Title(format!("主目标 · {}", task.status)));
        assert!(rows.contains(&Detail::Goal("原始正文".into())), "{rows:?}");
        assert!(!rows.contains(&Detail::Head("轮次输入 / 输出".into())));
        assert!(rows.iter().any(|row| matches!(row,
            Detail::Addition { source, text, .. }
                if source == "#1" && text == "新增输入\n\n保留段落")));
        assert!(rows.contains(&Detail::Meta("  · 依据：已完成第一轮输出摘要".into())));
        assert!(
            rows.iter().any(|row| matches!(row,
            Detail::Addition { source, text, .. }
                if source == "#2" && text == "第二次追加")),
            "{rows:?}"
        );
        assert!(rows.iter().all(|row| match row {
            Detail::Body(text) | Detail::Meta(text) | Detail::Step(_, text) =>
                !text.contains("运行时，发现"),
            _ => true,
        }));
        assert_eq!(task.goal, before.goal);
    }

    #[test]
    fn additions_stay_above_checks_with_or_without_matching_steps() {
        let mut task = task();
        task.goal = "goal\n\n新增要求（来源 job-a 第 1 轮）：\nfirst\n\nparagraph\n\n新增要求（来源 job-b 第 12 轮）：\nsecond".into();
        task.acceptance = vec![
            "checked".into(),
            "[来源 job-a 第 1 轮] evidence".into(),
            "unchecked".into(),
        ];
        task.acceptance_result = vec![crate::protocol::AcceptanceResult {
            text: "checked".into(),
            result: "pass".into(),
            evidence: "recorded evidence".into(),
            step: 0,
        }];
        for with_steps in [false, true] {
            task.steps = if with_steps {
                vec![TaskStep {
                    n: 1,
                    job_id: "job-a".into(),
                    title: "step".into(),
                    status: StepStatus::Running,
                    ..Default::default()
                }]
            } else {
                Vec::new()
            };
            let before = serde_json::to_value(&task).unwrap();
            let rows = detail(&task, &task.steps, None, "");
            let checks = rows
                .iter()
                .position(|row| *row == Detail::Head("Todos 1/3".into()))
                .unwrap();
            let additions: Vec<_> = rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| match row {
                    Detail::Addition { source, text, .. } => Some((index, source, text)),
                    _ => None,
                })
                .collect();
            assert_eq!(additions.len(), 2, "{rows:?}");
            assert_eq!(additions[0].1, "#1");
            assert_eq!(additions[0].2, "first\n\nparagraph");
            assert_eq!(additions[1].1, "#12");
            assert_eq!(additions[1].2, "second");
            assert!(additions.iter().all(|(index, _, _)| *index < checks));
            assert!(rows[..checks].contains(&Detail::Meta("  · 依据：evidence".into())));
            assert!(rows.contains(&Detail::Body("[x]: checked".into())));
            assert!(rows.contains(&Detail::Body("[ ]: unchecked".into())));
            assert!(rows.contains(&Detail::Body("[ ]: [来源 job-a 第 1 轮] evidence".into())));
            assert!(!rows.iter().any(|row| matches!(row,
                Detail::Meta(text) if text.starts_with("  · #"))));
            assert_eq!(serde_json::to_value(&task).unwrap(), before);
        }
    }

    #[test]
    fn additions_do_not_deduplicate_partial_matches_or_parse_ordinary_prose() {
        let mut task = task();
        task.title = "主目标".into();
        task.goal = "主目标\n\n新增要求（来源 job-a 第 1 轮）：\n主目标的补充\n完整内容".into();
        let rows = detail(&task, &steps_or_plan(&task, None), None, "");
        assert!(
            rows.iter().any(|row| matches!(row,
            Detail::Addition { source, text, .. }
                if source == "#1" && text == "主目标的补充\n完整内容")),
            "{rows:?}"
        );
        for body in [
            "新增要求（来源 job-a 第 零 轮）：\n普通正文",
            "新增要求（来源 job-a 第 0 轮）：\n普通正文",
            "新增要求（来源  第 1 轮）：\n普通正文",
            "段内新增要求（来源 job-a 第 1 轮）：\n普通正文",
            "新增要求（来源 job-a 第 1 轮）：",
        ] {
            task.goal = format!("主目标\n\n{body}");
            let rows = detail(&task, &[], None, "");
            assert!(rows.contains(&Detail::Goal(body.into())), "{rows:?}");
            assert!(!rows.iter().any(|row| match row {
                Detail::Body(text) | Detail::Meta(text) | Detail::Step(_, text) =>
                    text.contains("运行时，发现"),
                _ => false,
            }));
        }
        task.goal = "主目标\n\n新增要求（来源 job-a 第 1 轮）：\n主目标".into();
        let rows = detail(&task, &steps_or_plan(&task, None), None, "");
        assert!(!rows
            .iter()
            .any(|row| matches!(row, Detail::Addition { .. })));
        assert!(!rows.iter().any(|row| matches!(row,
            Detail::Step(_, text) if text.contains("主目标"))));
    }

    #[test]
    fn priority_shows_literal_scheduler_value() {
        for priority in [0, 1, 9, 10, 12, -5, i32::MIN, i32::MAX] {
            let mut task = task();
            task.priority = priority;
            let rows = detail(&task, &[], None, "");
            let tier = crate::jobs::task::tier_from_priority(priority);
            assert!(rows.contains(&Detail::Meta(format!(
                "优先级 {}（{}）",
                tier.code(),
                tier.note()
            ))));
        }
    }

    #[test]
    fn decisions_render_inside_origin_step_without_duplicate_or_editable_answer() {
        let mut task = task();
        task.cursor = 3;
        let confirmation = crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 2,
            question: crate::protocol::TaskQuestion {
                id: "q".into(),
                prompt: "范围？".into(),
                allow_input: true,
                options: vec![crate::protocol::TaskOption {
                    id: "1".into(),
                    label: "桌面".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            answer: Some(crate::protocol::TaskAnswer {
                task_id: task.id.clone(),
                question_id: "q".into(),
                version: String::new(),
                submission_id: "s".into(),
                choice: Some("1".into()),
                text: "不动移动端".into(),
            }),
        };
        let mut steps = steps();
        steps[1].confirmations.push(confirmation.clone());
        task.confirmation = Some(confirmation.clone());
        for active in [Some(confirmation), None] {
            task.confirmation = active;
            let rows = detail(&task, &steps, None, "");
            let origin = rows
                .iter()
                .position(|row| {
                    matches!(row,
                    Detail::Step(_, text) if text.contains("step-2"))
                })
                .unwrap();
            let next = rows
                .iter()
                .position(|row| {
                    matches!(row,
                    Detail::Step(_, text) if text.contains("step-3"))
                })
                .unwrap();
            let question = Detail::Body("  范围？".into());
            let at = rows.iter().position(|row| row == &question).unwrap();
            assert!(origin < at && at < next);
            assert_eq!(rows.iter().filter(|row| **row == question).count(), 1);
            assert!(rows.contains(&Detail::Body("  已选：桌面".into())));
            assert!(rows.contains(&Detail::Body("  回答：不动移动端".into())));
            assert!(!rows.iter().any(|row| matches!(
                row,
                Detail::Choice(..) | Detail::AnswerInput | Detail::AnswerSubmit
            )));
        }
    }

    #[test]
    fn recent_result_prose_has_no_task_detail_slot() {
        for status in [
            "inflight",
            "running",
            "tool-wait",
            "queued",
            "planned",
            "scheduled",
            "paused",
            "blocked",
            "accepted",
        ] {
            let mut task = task();
            task.status = status.into();
            task.result = "previous result".into();
            let steps = steps_or_plan(&task, None);
            let details = detail(&task, &steps, None, "");
            let rendered = details
                .iter()
                .any(|line| *line == Detail::Body("  · 最近结果：previous result".into()));
            assert!(!rendered, "{status}");
            assert!(!details.contains(&Detail::Head("最近结果".into())));
        }
    }

    #[test]
    fn status_notice_is_state_driven_and_does_not_change_task_data() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut task = task();
        task.result = "卡点：缺少访问权限".into();
        let confirmation = crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 2,
            question: crate::protocol::TaskQuestion {
                id: "q".into(),
                prompt: "选择发布范围？".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: None,
        };
        let mut answered = confirmation.clone();
        answered.answer = Some(crate::protocol::TaskAnswer {
            task_id: task.id.clone(),
            question_id: "q".into(),
            version: String::new(),
            submission_id: "s".into(),
            choice: None,
            text: "桌面".into(),
        });
        let mut withdrawn = confirmation.clone();
        withdrawn.withdrawn = true;
        for status in [
            "inflight",
            "tool-wait",
            "queued",
            "paused",
            "accepted",
            "blocked",
            "failed",
            "error",
        ] {
            for question in [
                None,
                Some(confirmation.clone()),
                Some(answered.clone()),
                Some(withdrawn.clone()),
            ] {
                for steps in [Vec::new(), steps()] {
                    task.status = status.into();
                    task.confirmation = question.clone();
                    task.steps = steps;
                    let before = serde_json::to_value(&task).unwrap();
                    let rows = detail(&task, &task.steps, None, "");
                    let blocked = matches!(status, "blocked" | "failed" | "error");
                    let pending = question
                        .as_ref()
                        .is_some_and(|c| c.answer.is_none() && !c.withdrawn);
                    let expected = if pending {
                        "待决：选择发布范围？"
                    } else {
                        "阻塞：缺少访问权限"
                    };
                    assert_eq!(
                        rows.contains(&Detail::Head(expected.into())),
                        blocked,
                        "{status}: {rows:?}"
                    );
                    assert!(!rows.iter().any(|row| matches!(row, Detail::Head(text)
                        if text.starts_with("步骤") || text.contains("卡在：")
                            || text.contains("还剩") || text.contains("待裁断"))));
                    assert_eq!(serde_json::to_value(&task).unwrap(), before);

                    if blocked {
                        let mut ui = super::super::tests::sample();
                        ui.tasks.sync(vec![task.clone()]);
                        super::super::tasks::open_task(&mut ui, &task.id);
                        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                        terminal
                            .draw(|frame| super::super::frame::draw(frame, &mut ui))
                            .unwrap();
                        let rendered = super::super::tests::frame_text(&terminal);
                        assert!(rendered.contains(expected), "{rendered}");
                    }
                }
            }
        }
    }

    #[test]
    fn acceptance_has_own_section_below_goal_without_internal_flags() {
        let mut task = task();
        task.status = "accepted".into();
        task.result = "RUMI_LOOP {...}\nacceptance_done\n闭环继续\n验收结论：通过\n真实结果".into();
        task.acceptance = vec!["构建命令成功".into()];
        let mut steps = steps();
        steps[2].status = StepStatus::Done;
        let rows = detail(
            &task,
            &steps,
            Some("闭环继续\n验收结论：通过\n仍在执行"),
            "",
        );
        assert!(rows.contains(&Detail::Body("[ ]: 构建命令成功".into())));
        let checks = rows
            .iter()
            .position(|row| *row == Detail::Head("Todos 0/1".into()))
            .unwrap();
        let step = rows
            .iter()
            .position(|row| matches!(row, Detail::Step(..)))
            .unwrap();
        assert!(checks < step);
        let rendered = format!("{rows:?}");
        for forbidden in ["验收结论：通过", "闭环继续", "acceptance_done", "RUMI_LOOP"] {
            assert!(!rendered.contains(forbidden));
        }
        assert!(!rendered.contains("真实结果"));
        assert!(rendered.contains("仍在执行"));
        task.status = "inflight".into();
        let rows = detail(&task, &steps, None, "");
        let rendered = format!("{rows:?}");
        for forbidden in [
            "验收结论",
            "验收完成标志",
            "闭环继续",
            "acceptance_done",
            "RUMI_LOOP",
        ] {
            assert!(!rendered.contains(forbidden));
        }
    }

    #[test]
    fn verification_detail_only_renders_checks_not_terminal_prose() {
        use ratatui::{backend::TestBackend, Terminal};

        for status in ["done", "accepted", "blocked"] {
            for result in ["pass", "fail", "unverified"] {
                for prose in ["已完成", "无遗留", "四项均过", "复用证据"] {
                    let mut task = task();
                    task.status = status.into();
                    task.result = prose.into();
                    task.acceptance = vec!["original check".into()];
                    task.acceptance_result = vec![crate::protocol::AcceptanceResult {
                        text: task.acceptance[0].clone(),
                        result: result.into(),
                        evidence: "fixture:42".into(),
                        ..Default::default()
                    }];
                    for steps in [Vec::new(), steps()] {
                        let before = serde_json::to_value(&task).unwrap();
                        let rows = detail(&task, &steps, None, "");
                        assert!(!rows.contains(&Detail::Head("核对：".into())));
                        let todos = rows
                            .iter()
                            .position(|row| {
                                *row == Detail::Head(format!(
                                    "Todos {}/1",
                                    usize::from(result == "pass")
                                ))
                            })
                            .unwrap();
                        assert_eq!(
                            rows[todos + 1],
                            Detail::Body(format!(
                                "[{}]: original check",
                                if result == "pass" { "x" } else { " " }
                            ))
                        );
                        if result == "unverified" {
                            assert!(!rows.contains(&Detail::Meta("  未验证；fixture:42".into())));
                        } else {
                            let check = &task.acceptance_result[0];
                            assert!(rows.contains(&Detail::Meta(format!(
                                "  {}；fixture:42",
                                check.label()
                            ))));
                        }
                        assert_eq!(
                            rows.contains(&Detail::Head(format!("阻塞：{prose}"))),
                            status == "blocked"
                        );
                        assert_eq!(serde_json::to_value(&task).unwrap(), before);
                        let mut ui = super::super::tests::sample();
                        let mut rendered_task = task.clone();
                        rendered_task.steps = steps;
                        ui.tasks.sync(vec![rendered_task]);
                        super::super::tasks::open_task(&mut ui, &task.id);
                        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                        terminal
                            .draw(|frame| super::super::frame::draw(frame, &mut ui))
                            .unwrap();
                        let rendered = super::super::tests::frame_text(&terminal);
                        assert!(!rendered.contains("核对："), "{rendered}");
                        assert!(rendered.contains("original check"), "{rendered}");
                        assert!(
                            rendered
                                .contains(&format!("Todos {}/1", usize::from(result == "pass"))),
                            "{rendered}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn live_progress_follows_running_step_and_moves_on_transition() {
        let task = task();
        let mut steps = steps();
        for current in 0..steps.len() {
            if current > 0 {
                steps[current - 1].status = StepStatus::Done;
            }
            steps[current].status = StepStatus::Running;
            let rows = detail(&task, &steps, Some("working"), "now");
            let running = rows
                .iter()
                .position(|row| matches!(row, Detail::Step(StepStatus::Running, _)))
                .unwrap();
            let progress = Detail::Progress("  working".into());
            assert_eq!(rows[running + 1], progress);
            assert_eq!(rows.iter().filter(|row| **row == progress).count(), 1);
            if current + 1 < steps.len() {
                assert!(matches!(
                    &rows[running + 2],
                    Detail::Step(StepStatus::Pending, text)
                        if text.contains(&format!("step-{}", current + 2))
                ));
            }
        }
    }

    #[test]
    fn live_progress_without_running_step_keeps_task_level_position() {
        let task = task();
        let steps = steps();
        let rows = detail(&task, &steps, Some("waiting"), "now");
        let last_step = rows
            .iter()
            .rposition(|row| matches!(row, Detail::Step(_, _)))
            .unwrap();
        let waiting = rows
            .iter()
            .position(|row| *row == Detail::Progress("  waiting".into()))
            .unwrap();
        assert!(waiting > last_step);

        let rows = detail(&task, &[], Some("waiting"), "now");
        assert!(rows.contains(&Detail::Progress("  waiting".into())));
        assert!(!rows.contains(&Detail::Head("步骤与进展".into())));
    }

    #[test]
    fn missing_or_empty_progress_adds_no_rows() {
        let task = task();
        let mut steps = steps();
        steps[1].status = StepStatus::Running;
        for steps in [steps.as_slice(), &[]] {
            let rows = detail(&task, steps, None, "now");
            assert_eq!(detail(&task, steps, Some(""), "now"), rows);
            assert!(!rows.contains(&Detail::Head("进展".into())));
        }
    }

    #[test]
    fn paused_progress_overrides_live_with_or_without_steps_and_disappears_on_resume() {
        let mut task = task();
        task.status = "paused".into();
        let mut steps = steps();
        steps[1].status = StepStatus::Running;
        for steps in [steps.as_slice(), &[]] {
            for reason in [
                "alice 手动暂停，可续跑",
                crate::jobs::task::DISCONNECT_NOTE,
                crate::jobs::task::ORPHAN_NOTE,
                "",
                crate::protocol::STOPPED,
            ] {
                task.status = "paused".into();
                task.result = reason.into();
                let rows = detail(&task, steps, Some("正在执行"), "now");
                let reason = match reason {
                    "" | crate::protocol::STOPPED => "原因未记录",
                    reason => reason,
                };
                let progress = Detail::Meta(format!("  已暂停：{reason}"));
                assert!(rows.contains(&progress));
                assert!(!rows.contains(&Detail::Head("进展".into())));
                assert!(!rows.contains(&Detail::Meta("  正在执行".into())));
                assert!(!rows.contains(&Detail::Progress("  正在执行".into())));
                assert!(!rows.contains(&Detail::Body("正在执行".into())));
                assert_eq!(detail(&task, steps, None, "now"), rows);
                for status in ["queued", "inflight"] {
                    task.status = status.into();
                    let resumed = detail(&task, steps, None, "now");
                    assert!(!resumed.contains(&progress));
                }
            }
        }
    }

    #[test]
    fn space_toggles_by_status() {
        assert_eq!(toggle_action("inflight"), Ok(TaskAction::Pause));
        assert_eq!(toggle_action("waiting"), Ok(TaskAction::Pause));
        assert_eq!(toggle_action("paused"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("blocked"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("planned"), Ok(TaskAction::Start));
        assert_eq!(toggle_action("queued"), Ok(TaskAction::Start));
        assert!(toggle_action("accepted").is_err());
        assert_eq!(toggle_action("cancelled"), Ok(TaskAction::Start));
        for (status, action, label) in [
            ("inflight", TaskAction::Pause, "暂停 ␣"),
            ("running", TaskAction::Pause, "暂停 ␣"),
            ("tool-wait", TaskAction::Pause, "暂停 ␣"),
            ("waiting", TaskAction::Pause, "暂停 ␣"),
            ("paused", TaskAction::Resume, "继续 ␣"),
            ("blocked", TaskAction::Resume, "继续 ␣"),
            ("planned", TaskAction::Start, "启动 ␣"),
            ("queued", TaskAction::Start, "启动 ␣"),
            ("cancelled", TaskAction::Start, "重启 ␣"),
        ] {
            assert_eq!(actions(status), vec![(action, label)]);
        }
        assert!(actions("accepted").is_empty());
    }
}
