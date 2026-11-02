//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::protocol::{StepStatus, Task, TaskAction, TaskStep, Todo, TodoStatus};

/// 列表分组：运行中 / 待开始 / 暂停·卡住 / 已结束。
pub(super) fn group(status: &str) -> usize {
    match status {
        "inflight" | "running" | "tool-wait" => 0,
        "queued" | "planned" | "scheduled" => 1,
        "paused" | "blocked" => 2,
        _ => 3,
    }
}

pub(super) const GROUPS: [&str; 4] = ["运行中", "待开始", "暂停·卡住", "已结束"];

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

/// 详情「内容」：目标 / 范围与禁区 / 步骤 N/M / 验收 / 底部 dim 元信息。
/// 简单任务（无步骤）只显示目标与验收。
pub(super) fn detail(
    task: &Task,
    steps: &[TaskStep],
    live: Option<&str>,
    updated: &str,
) -> Vec<Detail> {
    let goal = if task.goal.trim().is_empty() {
        &task.title
    } else {
        &task.goal
    };
    let mut out = vec![
        Detail::Blank,
        Detail::Head("目标".into()),
        Detail::Body(goal.trim().to_string()),
    ];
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
        }
        if let Some(live) = live.filter(|x| !x.is_empty()) {
            out.push(Detail::Meta(format!("  {live}")));
        }
    } else if let Some(live) = live.filter(|x| !x.is_empty()) {
        out.push(Detail::Blank);
        out.push(Detail::Head("进展".into()));
        out.push(Detail::Body(live.to_string()));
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
    if !task.result.is_empty() && group(&task.status) != 0 {
        out.push(Detail::Blank);
        out.push(Detail::Head("最近结果".into()));
        out.push(Detail::Body(task.result.clone()));
    }
    out.push(Detail::Blank);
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

/// 详情页按状态可用的操作。运行中：暂停 停止；paused/blocked：继续 停止；
/// planned/queued：启动 停止；已结束：无。
pub(super) fn actions(status: &str) -> Vec<(TaskAction, &'static str)> {
    match status {
        "inflight" | "running" | "tool-wait" => {
            vec![(TaskAction::Pause, "暂停 空格"), (TaskAction::Stop, "终止 qq")]
        }
        "paused" | "blocked" => vec![(TaskAction::Resume, "继续 空格"), (TaskAction::Stop, "终止 qq")],
        "planned" | "queued" => vec![(TaskAction::Start, "启动 空格"), (TaskAction::Stop, "终止 qq")],
        _ => Vec::new(),
    }
}

/// 空格：暂停/继续切换。运行中→暂停；paused/blocked→继续；planned/queued→启动。
pub(super) fn toggle_action(status: &str) -> Result<TaskAction, &'static str> {
    match status {
        "inflight" | "running" | "tool-wait" => Ok(TaskAction::Pause),
        "paused" | "blocked" => Ok(TaskAction::Resume),
        "planned" | "queued" => Ok(TaskAction::Start),
        _ => Err("任务已结束，没有可暂停或继续的"),
    }
}

/// qq 终止：第一次 q 只提示，窗口内第二次才发。
pub(super) const STOP_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) fn can_stop(status: &str) -> bool {
    actions(status).iter().any(|(a, _)| *a == TaskAction::Stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_toggles_by_status() {
        assert_eq!(toggle_action("inflight"), Ok(TaskAction::Pause));
        assert_eq!(toggle_action("paused"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("blocked"), Ok(TaskAction::Resume));
        assert_eq!(toggle_action("planned"), Ok(TaskAction::Start));
        assert_eq!(toggle_action("queued"), Ok(TaskAction::Start));
        assert!(toggle_action("accepted").is_err());
        assert!(toggle_action("cancelled").is_err());
        assert!(can_stop("inflight") && !can_stop("accepted"));
        assert!(actions("accepted").is_empty());
    }
}
