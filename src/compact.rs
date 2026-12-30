//! 手动 `/compact`：把较早的对话压成一条结构化摘要，保留最近一段原文，继续同一会话。
//! 只在用户敲 `/compact` 时触发，不做自动压缩；压缩前旧历史先归档（`history/archive/`）。

use std::path::Path;

use rig::providers::openai::OpenAI;
use rig_core::message::{AssistantContent, Message, ToolResultContent, UserContent};

use crate::tui::history;

/// 默认保留最近 10 轮原文（`/compact [N]` 或 `/compact [N]%` 可改）。
const KEEP_ROUNDS: usize = 10;
/// 保留的最近消息里，超过这么多字的工具结果折叠成头部（旧的已在摘要里）。
const FOLD_TOOL_CHARS: usize = 2000;
const FOLD_HEAD: usize = 300;
/// 每条消息进摘要提示时最多保留的字符数。
const PER_MSG_CAP: usize = 2000;
/// 摘要提示里旧对话文字的总额上限（超了留头、留尾、标省略）。
const TRANSCRIPT_CAP: usize = 200_000;
/// 摘要请求的输出上限。
const SUMMARY_MAX_TOKENS: u64 = 2048;

const SUMMARY_PREAMBLE: &str =
    "你是对话压缩助手。只输出 Markdown 摘要；不要调用工具，不要复述原文，不要编造没发生的事。";

/// 保留什么：最近 N 轮原文，或总字符的 N%（切点都落在用户提问上）。
pub(crate) enum Keep {
    Rounds(usize),
    Percent(u32),
}

impl Keep {
    /// `/compact` 的参数：`/compact`（默认 10 轮）/ `/compact 5`（5 轮）/ `/compact 20%`（保留 20% 字符）。
    pub(crate) fn parse(arg: &str) -> Self {
        let arg = arg.trim();
        if let Some(pct) = arg.strip_suffix('%').and_then(|s| s.trim().parse::<u32>().ok()).filter(|p| (1..=90).contains(p)) {
            return Keep::Percent(pct);
        }
        match arg.parse::<usize>() {
            Ok(n) if (1..=200).contains(&n) => Keep::Rounds(n),
            _ => Keep::Rounds(KEEP_ROUNDS),
        }
    }
}

/// 一次压缩的结果：摘要、新历史（摘要 + 保留的近期消息）、计数与归档文件名。
pub(crate) struct Compaction {
    pub(crate) summary: String,
    pub(crate) history: Vec<Message>,
    pub(crate) old_count: usize,
    pub(crate) kept_count: usize,
    pub(crate) archived: Option<String>,
}

pub(crate) async fn run(client: &OpenAI, model: &str, cwd: &Path, messages: Vec<Message>, keep: Keep) -> Result<Compaction, String> {
    let cut = split_point(&messages, keep).ok_or_else(|| "对话太短，无需压缩（或保留轮数已覆盖全部）".to_string())?;
    let (old, keep) = messages.split_at(cut);
    let prompt = format!(
        "把下面这段较早的对话历史压缩成结构化摘要，供后续对话接着用（后面还会看到最近一段原文，所以摘要要覆盖更早的内容）。\n\
用中文 Markdown，按这些小节写（没有就写「无」）：\n\
## 目标与任务\n## 用户偏好与禁忌（用户明确说过的要求 / 不要做的事）\n## 已定口径与决策\n## 做过的动作与结果（保留关键路径、commit、Issue 号、数字）\n## 在途 / 未完成 / 待定\n## 试过不行的路 / 注意的坑\n\
要求：只写事实，不编造；不确定的写「不确定」；保留关键标识（路径、commit、Issue 号、数字）；控制在 1200 字以内。\n\n===== 较早的对话（共 {} 条消息）=====\n{}",
        old.len(),
        transcript_text(old),
    );
    let request = rig_core::completion::CompletionRequest::new(prompt.as_str())
        .preamble(SUMMARY_PREAMBLE)
        .max_tokens(Some(SUMMARY_MAX_TOKENS));
    let response = client.completion(model).call(request).await.map_err(|e| format!("摘要请求失败：{e}"))?;
    let summary = response.text().trim().to_string();
    if summary.is_empty() {
        return Err("模型没有返回摘要".into());
    }
    let archived = history::archive(cwd).map(|p| p.file_name().and_then(|n| n.to_str()).unwrap_or("archive").to_string());
    let name = archived.clone().unwrap_or_else(|| "无".to_string());
    let mut history = Vec::with_capacity(keep.len() + 1);
    history.push(Message::system(format!("以下是本次对话较早部分的压缩摘要（原始对话已归档到 {name}，需要细节时可查）。\n\n{summary}")));
    history.extend(keep.iter().map(fold_big_tool_results));
    Ok(Compaction { summary, history, old_count: old.len(), kept_count: keep.len(), archived })
}

/// 保留段里超大的工具结果（> `FOLD_TOOL_CHARS` 字）折成头部 + 省略说明：这类占亿最大、半衰期最短。
fn fold_big_tool_results(message: &Message) -> Message {
    let Message::User { content } = message else { return message.clone() };
    let big = |t: &str| t.chars().count() > FOLD_TOOL_CHARS;
    let has_big = content.iter().any(|c| matches!(c, UserContent::ToolResult(r) if r.content.iter().any(|b| matches!(b, ToolResultContent::Text(t) if big(&t.text)))));
    if !has_big {
        return message.clone();
    }
    let content = content.iter().map(|c| match c {
        UserContent::ToolResult(r) => {
            let mut r = r.clone();
            r.content = r.content.iter().map(|b| match b {
                ToolResultContent::Text(t) if big(&t.text) => {
                    let n = t.text.chars().count();
                    let head: String = t.text.chars().take(FOLD_HEAD).collect();
                    let mut nt = t.clone();
                    nt.text = format!("{head}…（已省略 {n} 字）");
                    ToolResultContent::Text(nt)
                }
                other => other.clone(),
            }).collect();
            UserContent::ToolResult(r)
        }
        other => other.clone(),
    }).collect();
    Message::User { content }
}

fn is_user_turn_start(message: &Message) -> bool {
    matches!(message, Message::User { content } if content.first().is_some_and(|c| matches!(c, UserContent::Text(_))))
}

/// 切点：`Keep::Rounds(n)` 保留最近 n 轮；`Keep::Percent(p)` 保留约总字符的 p%；切点退到用户提问处，不拆回合。
fn split_point(messages: &[Message], keep: Keep) -> Option<usize> {
    if messages.len() < 4 {
        return None;
    }
    let cut = match keep {
        Keep::Rounds(n) => {
            let mut seen = 0usize;
            let mut idx = messages.len();
            while idx > 0 {
                idx -= 1;
                if is_user_turn_start(&messages[idx]) {
                    seen += 1;
                    if seen == n {
                        break;
                    }
                }
            }
            idx
        }
        Keep::Percent(pct) => {
            let total: usize = messages.iter().map(|m| message_text(m).chars().count() + 8).sum();
            let budget = (total * pct as usize / 100).max(1);
            let mut kept_chars = 0usize;
            let mut idx = messages.len();
            while idx > 0 && (kept_chars < budget || messages.len() - idx < 4) {
                idx -= 1;
                kept_chars += message_text(&messages[idx]).chars().count() + 8;
            }
            while idx > 0 && !is_user_turn_start(&messages[idx]) {
                idx -= 1;
            }
            idx
        }
    };
    (cut > 0).then_some(cut)
}

/// 把一条消息压成纯文字（图片/文档等不展开；工具结果留工具名与文字内容）。
fn message_text(message: &Message) -> String {
    match message {
        Message::System { content } => format!("[系统] {content}"),
        Message::User { content } => content.iter().map(|c| match c {
            UserContent::Text(t) => t.text.clone(),
            UserContent::ToolResult(r) => {
                let body: Vec<String> = r.content.iter().map(|c| match c {
                    ToolResultContent::Text(t) => t.text.clone(),
                    ToolResultContent::Json { value } => value.to_string(),
                    ToolResultContent::Image(_) => "[图片]".into(),
                }).collect();
                format!("[工具结果 {}] {}", r.name, body.join("\n"))
            }
            UserContent::Image(_) => "[图片]".into(),
            _ => "[其他内容]".into(),
        }).collect::<Vec<_>>().join("\n"),
        Message::Assistant(a) => a.content.iter().map(|c| match c {
            AssistantContent::Text(t) => t.text.clone(),
            AssistantContent::ToolCall(tc) => format!("[调用 {}] {}", tc.function.name, serde_json::to_string(&tc.function.arguments).unwrap_or_default()),
            AssistantContent::Reasoning(r) => format!("[思考] {}", r.text),
            AssistantContent::Image(_) => "[图片]".into(),
            _ => "[其他内容]".into(),
        }).collect::<Vec<_>>().join("\n"),
    }
}

fn cap_text(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…（截断 {n} 字）")
}

/// 旧对话的纯文本：每条截断到 `PER_MSG_CAP`；总额超过 `TRANSCRIPT_CAP` 时留头留尾并标省略条数。
fn transcript_text(messages: &[Message]) -> String {
    let parts: Vec<String> = messages.iter().map(|m| cap_text(&message_text(m), PER_MSG_CAP)).collect();
    let total: usize = parts.iter().map(|s| s.chars().count() + 8).sum();
    if total <= TRANSCRIPT_CAP {
        return parts.join("\n");
    }
    let head_budget = TRANSCRIPT_CAP * 2 / 5;
    let tail_budget = TRANSCRIPT_CAP - head_budget;
    let mut head = String::new();
    let mut i = 0;
    while i < parts.len() && head.chars().count() + parts[i].chars().count() < head_budget {
        head.push_str(&parts[i]);
        head.push('\n');
        i += 1;
    }
    let mut j = parts.len();
    let mut tail_len = 0usize;
    while j > i && tail_len + parts[j - 1].chars().count() < tail_budget {
        tail_len += parts[j - 1].chars().count();
        j -= 1;
    }
    format!("{head}…（中间省略 {} 条消息）…\n{}", j - i, parts[j..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rounds(n: usize) -> Vec<Message> {
        (0..n).flat_map(|i| [Message::user(format!("问{i}")), Message::assistant(format!("答{i}"))]).collect()
    }

    #[test]
    fn keep_parse_defaults_and_accepts_rounds_or_percent() {
        assert!(matches!(Keep::parse(""), Keep::Rounds(10)));
        assert!(matches!(Keep::parse("5"), Keep::Rounds(5)));
        assert!(matches!(Keep::parse("20%"), Keep::Percent(20)));
        assert!(matches!(Keep::parse("abc"), Keep::Rounds(10)));
        assert!(matches!(Keep::parse("999"), Keep::Rounds(10)), "越界回默认");
    }

    #[test]
    fn split_point_keeps_last_n_rounds() {
        let messages = rounds(12);
        let cut = split_point(&messages, Keep::Rounds(10)).expect("12 轮应该能切");
        assert!(cut > 0 && cut < messages.len());
        assert!(is_user_turn_start(&messages[cut]), "切点必须落在用户提问上：{cut}");
        assert_eq!(cut, 4, "保留最近 10 轮 → 切在第 3 轮开头（每轮 2 条）");
        assert!(split_point(&messages, Keep::Rounds(12)).is_none(), "保留轮数覆盖全部 → 不压");
        let pct = split_point(&messages, Keep::Percent(33)).expect("33% 能切");
        assert!(is_user_turn_start(&messages[pct]), "按百分比切也落在用户提问上：{pct}");
    }

    #[test]
    fn split_point_never_splits_a_turn_with_tool_results() {
        use rig_core::message::{AssistantMessage, ToolCall, ToolFunction, ToolName, ToolResult};
        let mut messages = Vec::new();
        for i in 0..8 {
            let call_id = rig_core::message::CallId::from_wire(format!("c{i}"));
            messages.push(Message::user(format!("问{i}")));
            messages.push(Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(ToolCall {
                id: call_id.clone(),
                function: ToolFunction { name: ToolName::new("shell").unwrap(), arguments: Default::default(), invalid_arguments: None },
                native: None,
            })])));
            messages.push(Message::User { content: vec![UserContent::ToolResult(ToolResult {
                call: call_id, name: ToolName::new("shell").unwrap(),
                content: vec![ToolResultContent::Text(rig_core::message::Text::new("ok".repeat(100)))], is_error: false,
            })] });
            messages.push(Message::assistant(format!("答{i}")));
        }
        let cut = split_point(&messages, Keep::Rounds(3)).expect("应该能切");
        assert!(is_user_turn_start(&messages[cut]), "切点只能落在用户提问（不是工具结果那条 User）：{cut}");
        assert!(cut.is_multiple_of(4), "落在整轮开头：{cut}");
    }

    #[test]
    fn split_point_returns_none_for_tiny_conversation() {
        assert!(split_point(&rounds(1), Keep::Rounds(10)).is_none());
    }

    #[test]
    fn kept_big_tool_results_are_folded_to_head() {
        use rig_core::message::{ToolResult, ToolName, Text};
        let mk = |body: String| Message::User { content: vec![UserContent::ToolResult(ToolResult {
            call: rig_core::message::CallId::from_wire("c1"), name: ToolName::new("shell").unwrap(),
            content: vec![ToolResultContent::Text(Text::new(body))], is_error: false,
        })] };
        let big = mk("x".repeat(FOLD_TOOL_CHARS + 500));
        let folded = fold_big_tool_results(&big);
        let text = message_text(&folded);
        assert!(text.contains("已省略"), "大工具结果要折叠：{text:.40}");
        assert!(text.chars().count() < FOLD_HEAD + 100, "只剩头部：{} 字", text.chars().count());
        let small = mk("ok".repeat(10));
        assert_eq!(message_text(&fold_big_tool_results(&small)), message_text(&small), "小工具结果不动");
    }

    #[test]
    fn transcript_truncates_long_messages_and_keeps_head_tail() {
        let long = Message::user("字".repeat(PER_MSG_CAP + 500));
        let text = message_text(&long);
        assert!(cap_text(&text, PER_MSG_CAP).contains("截断"), "长消息要截断并标注");
        let many: Vec<Message> = (0..600).map(|i| Message::user(format!("{i} {}", "长".repeat(PER_MSG_CAP)))).collect();
        let transcript = transcript_text(&many);
        assert!(transcript.contains("中间省略"), "总额超上限要留头留尾并标省略");
        assert!(transcript.chars().count() < TRANSCRIPT_CAP + 100, "总额仍受上限约束");
    }
}
