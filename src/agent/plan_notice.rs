//! 计划回执收件箱：`rumi_plan` 工具在发出 `ClientMsg::Plan` 后立刻返回成功，
//! 计划到底有没有写进任务卡只有 hub 知道。hub 拒绝时把原因投到这里，
//! rig 循环在下一次模型调用前把它插进上下文，模型才看得见自己没写成。
//!
//! 与追问（`agent::followup`）分开：追问是人给的，回执是系统给的；追问要 hub 确认插入，
//! 回执只要插进上下文就算落地。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

static INBOX: LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 收到 hub 退回的计划回执。空 job 或空原因直接忽略，同一原因只留一条。
pub(crate) fn push(job_id: &str, reason: &str) {
    let job_id = job_id.trim();
    let reason = reason.trim();
    if job_id.is_empty() || reason.is_empty() {
        return;
    }
    let mut inbox = INBOX.lock().unwrap();
    let list = inbox.entry(job_id.to_string()).or_default();
    if list.iter().any(|item| item == reason) {
        return;
    }
    list.push(reason.to_string());
}

/// 取走该 job 尚未插入的回执。
pub(crate) fn drain(job_id: &str) -> Vec<String> {
    if job_id.is_empty() {
        return Vec::new();
    }
    INBOX.lock().unwrap().remove(job_id).unwrap_or_default()
}

/// 本轮结束：丢弃残留，回执不跨轮携带（计划已经跟着本轮结束，旧原因不再成立）。
pub(crate) fn clear(job_id: &str) {
    if job_id.is_empty() {
        return;
    }
    INBOX.lock().unwrap().remove(job_id);
}

/// 插入上下文时的原文：说明工具已返回成功、失败的是落卡这一步。
pub(crate) fn message_text(reason: &str) -> String {
    format!(
        "【计划没写进任务卡】{}\n（rumi_plan 那次调用返回了成功，但计划没有落到任务卡上；请按原因修正后重发，或改用 rumi_task.update 补任务内容。）",
        reason.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_is_scoped_by_job_and_deduped() {
        push("job-a", "任务不在执行中");
        push("job-b", "对话会话不写任务卡");
        push("job-a", "任务不在执行中");
        push("job-a", "  ");
        let a = drain("job-a");
        assert_eq!(a, vec!["任务不在执行中".to_string()]);
        assert!(drain("job-a").is_empty());
        assert_eq!(drain("job-b"), vec!["对话会话不写任务卡".to_string()]);
    }

    #[test]
    fn message_says_tool_succeeded_but_card_did_not() {
        let text = message_text("任务不在执行中");
        assert!(text.contains("任务不在执行中"), "{text}");
        assert!(text.contains("返回了成功"), "{text}");
        assert!(text.contains("任务卡"), "{text}");
    }
}
