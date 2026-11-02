//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::protocol::{StepStatus, Task, TaskAction, TaskStep, Todo, TodoStatus};

/// 列表分组：运行中 / 待开始 / 暂停·卡住 / 已结束。
pub(super) fn group(status: &str) -> usize {
    match status {
        "inflight" | "running" | "tool-wait" => 0,
        "queued" | "planned" => 1,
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
            vec![(TaskAction::Pause, "暂停"), (TaskAction::Stop, "停止")]
        }
        "paused" | "blocked" => vec![(TaskAction::Resume, "继续"), (TaskAction::Stop, "停止")],
        "planned" | "queued" => vec![(TaskAction::Start, "启动"), (TaskAction::Stop, "停止")],
        _ => Vec::new(),
    }
}

/// 任务页按键：s 停止、p 暂停、r 继续/启动。按状态映射，状态不允许时给提示。
pub(super) fn key_action(status: &str, key: char) -> Result<TaskAction, &'static str> {
    let action = match key {
        's' => TaskAction::Stop,
        'p' => TaskAction::Pause,
        'r' if matches!(status, "planned" | "queued") => TaskAction::Start,
        'r' => TaskAction::Resume,
        _ => return Err("未知按键"),
    };
    // r 对 error/failed/done 也允许续跑（hub 再判一次）。
    if key == 'r' && matches!(status, "error" | "failed" | "done") {
        return Ok(action);
    }
    if actions(status).iter().any(|(a, _)| *a == action) {
        Ok(action)
    } else {
        Err(match key {
            's' => "这个任务不能停止",
            'p' => "只能暂停正在执行的任务",
            _ => "这个任务不能继续",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_follow_status() {
        assert_eq!(key_action("inflight", 'p'), Ok(TaskAction::Pause));
        assert_eq!(key_action("inflight", 's'), Ok(TaskAction::Stop));
        assert_eq!(key_action("paused", 'r'), Ok(TaskAction::Resume));
        assert_eq!(key_action("planned", 'r'), Ok(TaskAction::Start));
        assert!(key_action("paused", 'p').is_err());
        assert!(key_action("accepted", 's').is_err());
        assert!(key_action("cancelled", 'r').is_err());
        assert!(actions("accepted").is_empty());
    }
}
