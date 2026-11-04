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

/// 详情「内容」：标题 / 完整目标 / 范围与禁区 / 步骤 N/M / 验收 / 底部 dim 元信息。
/// 实时进展紧跟运行步骤；没有运行步骤时保留任务级展示。
pub(super) fn detail(
    task: &Task,
    steps: &[TaskStep],
    live: Option<&str>,
    updated: &str,
) -> Vec<Detail> {
    let paused = task.status == "paused";
    let mut live = live.filter(|x| !x.is_empty() && !paused);
    let mut out = vec![
        Detail::Blank,
        Detail::Head("标题".into()),
        Detail::Body(task.title.trim().to_string()),
    ];
    if !task.goal.trim().is_empty() && task.goal.trim() != task.title.trim() {
        out.push(Detail::Blank);
        out.push(Detail::Head("目标".into()));
        out.push(Detail::Body(task.goal.trim().to_string()));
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
    if !steps.is_empty() {
        let done = steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        out.push(Detail::Blank);
        out.push(Detail::Head(format!("步骤 {done}/{}", steps.len())));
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
            if s.status == StepStatus::Running {
                if let Some(live) = live.take() {
                    out.push(Detail::Meta(format!("  {live}")));
                }
            }
        }
        if let Some(live) = live {
            out.push(Detail::Meta(format!("  {live}")));
        }
    } else if let Some(live) = live {
        out.push(Detail::Blank);
        out.push(Detail::Head("进展".into()));
        out.push(Detail::Body(live.to_string()));
    }
    if paused {
        let reason = match task.result.trim() {
            "" | crate::protocol::STOPPED => "原因未记录",
            reason => reason,
        };
        out.push(Detail::Blank);
        out.push(Detail::Head("进展".into()));
        out.push(Detail::Body(format!("已暂停：{reason}")));
    }
    if let Some(confirmation) = &task.confirmation {
        out.push(Detail::Blank);
        out.push(Detail::Head("进展 · 人工确认（i 编辑，Esc 返回）".into()));
        out.push(Detail::Body(confirmation.question.prompt.clone()));
        for (index, option) in confirmation.question.options.iter().enumerate() {
            out.push(Detail::Choice(index, option.label.clone()));
        }
        if confirmation.question.allow_input {
            out.push(Detail::AnswerInput);
        }
        out.push(Detail::AnswerSubmit);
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
        out.push(Detail::Meta(format!("依赖：{}", task.depends_on.join(", "))));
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
            assert_eq!(rows[1], Detail::Head("标题".into()));
            assert_eq!(rows[2], Detail::Body(title.into()));
            assert!(rows.windows(2).any(|pair| {
                pair == [Detail::Head("目标".into()), Detail::Body(task.goal.clone())]
            }));
        }
        for goal in ["", "C", " C \n"] {
            task.goal = goal.into();
            let rows = detail(&task, &[], None, "");
            assert_eq!(rows[2], Detail::Body("C".into()));
            assert!(!rows.contains(&Detail::Head("目标".into())));
        }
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
            let progress = Detail::Meta("  working".into());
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
        assert_eq!(rows[last_step + 1], Detail::Meta("  waiting".into()));

        let rows = detail(&task, &[], Some("waiting"), "now");
        assert!(rows.windows(2).any(|pair| {
            pair == [Detail::Head("进展".into()), Detail::Body("waiting".into())]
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
                let progress = Detail::Body(format!("已暂停：{reason}"));
                assert!(rows
                    .windows(2)
                    .any(|pair| { pair == [Detail::Head("进展".into()), progress.clone()] }));
                assert!(!rows.contains(&Detail::Meta("  正在执行".into())));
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
