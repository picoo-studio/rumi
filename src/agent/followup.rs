//! 追问收件箱：任务正在执行时，hub 把追问按 job 投到执行进程，
//! 执行端取走并插入同一轮——rig 循环在下一次模型调用前注入，headless 引擎
//! （如 copilot）用 `session.send` 的 immediate 模式在工具→模型边界插话。
//! 只按 job id 归属，不跨任务、不进聊天。

use super::inbox::Inbox;

/// 执行端回报“已插入”的任务事件动作名。
pub(crate) const INJECTED_ACTION: &str = "followup_injected";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Followup {
    pub id: String,
    pub text: String,
}

static INBOX: Inbox<Followup> = Inbox::new();

/// 收到 hub 转来的追问。空 job 或空文本直接忽略。
pub(crate) fn push(job_id: &str, id: &str, text: &str) {
    if job_id.trim().is_empty() {
        return;
    }
    if text.trim().is_empty() {
        return;
    }
    INBOX.push(job_id, |item| item.id == id, || Followup {
        id: id.to_string(),
        text: text.to_string(),
    });
}

/// 取走该 job 尚未插入的追问。
pub(crate) fn drain(job_id: &str) -> Vec<Followup> {
    INBOX.drain(job_id)
}

/// 本轮结束：丢弃残留（hub 会把没确认插入的追问另行续跑）。
pub(super) fn clear(job_id: &str) {
    INBOX.clear(job_id);
}

/// 只限制注入模型上下文的追问；收件箱与续跑仍保留原文。
pub(crate) const TEXT_MAX_CHARS: usize = 6_000;

/// 插入模型上下文时的原文包装：标明是执行途中收到的追问。
pub(crate) fn message_text(text: &str) -> String {
    crate::prompts::runtime::followup_message_text(text, TEXT_MAX_CHARS)
}
