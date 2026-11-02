//! 任务页的控制动作（P3）与详情呈现（P5）。tasks.rs 只做布局和接线。

use crate::protocol::TaskAction;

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
