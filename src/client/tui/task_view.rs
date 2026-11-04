//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::protocol::{StepStatus, Task, TaskAction, TaskStep, Todo, TodoStatus};

/// 列表分组：待确认·卡住 / 待开始 / 运行中 / 暂停 / 已结束。
pub(super) fn group(status: &str) -> usize {
    match status {
        "blocked" => 0,
        "queued" | "planned" | "scheduled" => 1,
        "inflight" | "running" | "tool-wait" => 2,
        "paused" => 3,
        _ => 4,
    }
}

pub(super) const GROUPS: [&str; 5] = ["待确认·卡住", "待开始", "运行中", "暂停", "已结束"];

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

/// 详情的一行，按层次着色（tasks.rs 负责配色）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Detail {
    Head(String),
    Title(String),
    Goal(String),
    Progress(String),
    Body(String),
    Meta(String),
    Step(StepStatus, String),
    Choice(usize, String),
    AnswerInput,
    AnswerSubmit,
    Blank,
}

fn span(step: &TaskStep) -> String {
    let t = |ms: u64| crate::protocol::hhmm(ms);
    match (step.started_ms, step.ended_ms) {
        (0, _) => String::new(),
        (a, 0) => format!(" · {}–", t(a)),
        (a, b) => format!(" · {}–{}", t(a), t(b)),
    }
}

/// 没有 steps 但有实时 plan 时，临时换算成步骤展示。
pub(super) fn steps_or_plan(task: &Task, plan: Option<&[Todo]>) -> Vec<TaskStep> {
    if !task.steps.is_empty() {
        return task.steps.clone();
    }
    plan.unwrap_or(&task.todos)
        .iter()
        .enumerate()
        .map(|(i, item)| TaskStep {
            n: i as u32 + 1,
            title: item.title.clone(),
            status: match item.status {
                TodoStatus::Pending => StepStatus::Pending,
                TodoStatus::InProgress => StepStatus::Running,
                TodoStatus::Completed => StepStatus::Done,
                TodoStatus::Failed => StepStatus::Failed,
                TodoStatus::Skipped => StepStatus::Skipped,
            },
            agent: task.runner.clone(),
            ..TaskStep::default()
        })
        .collect()
}

fn decision(out: &mut Vec<Detail>, confirmation: &crate::protocol::TaskConfirmation) {
    if let Some(answer) = &confirmation.answer {
        out.push(Detail::Meta("  决策 · 已提交".into()));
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
    let title = task.title.trim();
    let goal = task.goal.trim();
    let goal_body = match goal.split_once('\n') {
        Some((first, rest)) if first.trim() == title => rest.trim(),
        _ if goal == title => "",
        _ => goal,
    };
    let mut out = vec![
        Detail::Head("目标".into()),
        Detail::Title(title.to_string()),
    ];
    if !goal_body.is_empty() {
        out.push(Detail::Blank);
        out.push(Detail::Goal(goal_body.to_string()));
    }
    if let Some(iteration) = task.iteration {
        out.push(Detail::Body(iteration.label()));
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
    if !steps.is_empty() || live.is_some() || task.confirmation.is_some() {
        let done = steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        out.push(Detail::Blank);
        out.push(Detail::Head(if steps.is_empty() {
            "步骤与进展".into()
        } else {
            format!("步骤 {done}/{}", steps.len())
        }));
        for s in steps {
            let agent = if s.agent.is_empty() {
                task.runner.as_str()
            } else {
                s.agent.as_str()
            };
            out.push(Detail::Step(
                s.status,
                format!(
                    "{} {}. {}  {agent}{}",
                    crate::jobs::control::mark(s.status),
                    s.n,
                    s.title,
                    span(s)
                ),
            ));
            if !s.summary.is_empty() && live != Some(s.summary.as_str()) {
                out.push(Detail::Meta(format!("  {}", s.summary)));
            }
            if s.status == StepStatus::Running {
                if let Some(live) = live.take() {
                    out.push(progress(live));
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
            out.push(progress(live));
        }
    }
    if !steps.iter().any(|s| Some(s.n) == target) {
        if let Some(confirmation) = &task.confirmation {
            decision(&mut out, confirmation);
        }
    }
    out.push(Detail::Blank);
    out.push(Detail::Head("验收".into()));
    if task.acceptance.is_empty() {
        out.push(Detail::Meta("（未设）".into()));
    } else {
        out.extend(
            task.acceptance
                .iter()
                .map(|x| Detail::Body(format!("· {x}"))),
        );
    }
    if !task.result.is_empty()
        && !matches!(task.status.as_str(), "inflight" | "running" | "tool-wait")
    {
        out.push(Detail::Blank);
        out.push(Detail::Head("最近结果".into()));
        out.push(Detail::Body(task.result.clone()));
    }
    out.push(Detail::Blank);
    out.push(Detail::Meta(format!(
        "优先级 P{}（数值越大越先执行）",
        task.priority
    )));
    if task.queue_order > 0 {
        out.push(Detail::Meta(format!(
            "计划执行 · 排队 #{}（出队时重检冲突，不抢占）",
            task.queue_order
        )));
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
    let source = if task.source.is_empty() {
        String::new()
    } else {
        format!(" · 来源 {}", task.source)
    };
    out.push(Detail::Meta(format!(
        "{} · 发起 {}{source} · 更新 {updated} · {}",
        task.status, task.from, task.id
    )));
    out
}

/// 详情页按状态可用的操作。运行中：暂停；paused/blocked：继续；
/// planned/queued：启动；已结束：无。
pub(super) fn actions(status: &str) -> Vec<(TaskAction, &'static str)> {
    match status {
        "inflight" | "running" | "tool-wait" => vec![(TaskAction::Pause, "暂停 ␣")],
        "paused" | "blocked" => vec![(TaskAction::Resume, "继续 ␣")],
        "planned" | "queued" => vec![(TaskAction::Start, "启动 ␣")],
        _ => Vec::new(),
    }
}

/// 空格：暂停/继续切换。运行中→暂停；paused/blocked→继续；planned/queued→启动。
pub(super) fn toggle_action(status: &str) -> Result<TaskAction, &'static str> {
    match status {
        "inflight" | "running" | "tool-wait" => Ok(TaskAction::Pause),
        "paused" | "blocked" => Ok(TaskAction::Resume),
        "planned" | "queued" => Ok(TaskAction::Start),
        "done" | "accepted" => Err("任务已结束，没有可暂停或继续的"),
        _ => Err("任务已结束，没有可暂停或继续的"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Task {
        Task {
            id: "task".into(),
            job_id: "job".into(),
            scope: crate::protocol::Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            title: "goal".into(),
            status: "inflight".into(),
            result: String::new(),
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
            cron: String::new(),
            confirmation: None,
            iteration: None,
        }
    }

    #[test]
    fn scheduling_resources_and_dependencies_survive_snapshot_and_render() {
        let mut task = task();
        task.resources = vec!["file:/repo/src/lib.rs".into(), "device:fixture".into()];
        task.depends_on = vec!["upstream".into()];
        let mut json = serde_json::to_value(&task).unwrap();
        let decoded: Task = serde_json::from_value(json.clone()).unwrap();
        let details = detail(&decoded, &[], None, "");
        assert!(details.iter().any(|line| matches!(line, Detail::Meta(text)
            if text == "资源：file:/repo/src/lib.rs, device:fixture")));
        assert!(details.iter().any(|line| matches!(line, Detail::Meta(text)
            if text == "依赖：upstream")));
        json.as_object_mut().unwrap().remove("depends_on");
        let legacy: Task = serde_json::from_value(json).unwrap();
        assert!(legacy.depends_on.is_empty());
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
    fn detail_uses_shared_title_and_keeps_complete_goal() {
        let mut task = task();
        for title in ["A", "B", "C"] {
            task.title = title.into();
            task.goal = "原始需求\n\n追加要求".into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(rows[0], Detail::Head("目标".into()));
            assert_eq!(rows[1], Detail::Title(title.into()));
            assert!(rows.contains(&Detail::Goal(task.goal.clone())));
            assert_eq!(
                rows.iter()
                    .filter(|r| **r == Detail::Head("目标".into()))
                    .count(),
                1
            );
            assert!(!rows.contains(&Detail::Head("标题".into())));
        }
        for goal in ["", "C", " C \n"] {
            task.goal = goal.into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(rows[1], Detail::Title("C".into()));
            assert_eq!(rows[0], Detail::Head("目标".into()));
            assert!(!rows.iter().any(|row| matches!(row, Detail::Goal(_))));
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
            assert_eq!(rows[1], Detail::Title(task.title.clone()));
            assert!(rows.contains(&Detail::Goal(body.into())), "{rows:?}");
        }
        task.title.clear();
        task.goal = "完整正文".into();
        assert!(detail(&task, &[], None, "").contains(&Detail::Goal(task.goal)));
    }

    #[test]
    fn priority_shows_literal_scheduler_value() {
        for priority in [0, 1, 9, 10, 12, -5, i32::MIN, i32::MAX] {
            let mut task = task();
            task.priority = priority;
            let rows = detail(&task, &[], None, "");
            assert!(rows.contains(&Detail::Meta(format!(
                "优先级 P{priority}（数值越大越先执行）"
            ))));
            assert!(!rows.contains(&Detail::Meta(format!(
                "优先级 {priority}（数值越大越先执行）"
            ))));
        }
    }

    #[test]
    fn decisions_render_inside_origin_step_without_duplicate_or_editable_answer() {
        let mut task = task();
        task.cursor = 3;
        let confirmation = crate::protocol::TaskConfirmation {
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
    fn recent_result_visibility_does_not_depend_on_list_group_order() {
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
            let details = detail(&task, &[], None, "");
            assert_eq!(
                details.contains(&Detail::Head("最近结果".into())),
                !matches!(status, "inflight" | "running" | "tool-wait"),
                "{status}"
            );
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
        assert_eq!(rows[last_step + 1], Detail::Progress("  waiting".into()));

        let rows = detail(&task, &[], Some("waiting"), "now");
        assert!(rows.windows(2).any(|pair| {
            pair == [
                Detail::Head("步骤与进展".into()),
                Detail::Progress("  waiting".into()),
            ]
        }));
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
        assert_eq!(toggle_action("paused"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("blocked"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("planned"), Ok(TaskAction::Start));
        assert_eq!(toggle_action("queued"), Ok(TaskAction::Start));
        assert!(toggle_action("accepted").is_err());
        assert!(toggle_action("cancelled").is_err());
        for (status, action, label) in [
            ("inflight", TaskAction::Pause, "暂停 ␣"),
            ("running", TaskAction::Pause, "暂停 ␣"),
            ("tool-wait", TaskAction::Pause, "暂停 ␣"),
            ("paused", TaskAction::Resume, "继续 ␣"),
            ("blocked", TaskAction::Resume, "继续 ␣"),
            ("planned", TaskAction::Start, "启动 ␣"),
            ("queued", TaskAction::Start, "启动 ␣"),
        ] {
            assert_eq!(actions(status), vec![(action, label)]);
        }
        assert!(actions("accepted").is_empty());
    }
}
