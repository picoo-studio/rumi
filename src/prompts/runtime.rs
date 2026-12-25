pub(crate) const IMAGE_ONLY_REQUEST: &str = "请识别图片内容";

pub(crate) const SESSION_PROGRESS: &str = "\n\n本轮能直接做完就先调用工具做完，再一次性说结果；不报「在看」「稍等」这类没有进展的话。确实要转后台或等用户决定，再用一句话说清接下来会怎样。";

pub(crate) fn task_result_history_line(task_id: &str, title: &str, text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    format!(
        "任务 {task_id}「{}」有结果：{}（全文在该任务里，追问直接在对话里说）",
        crate::clip_head(title.trim(), 40),
        crate::clip_head(first, 80)
    )
}

pub(crate) fn followup_message_text(text: &str, max_chars: usize) -> String {
    format!(
        "【执行途中收到的追问】\n{}\n（请结合当前进度处理这条追问，再继续本任务。）",
        crate::clip_head(text.trim(), max_chars)
    )
}

pub(crate) fn tool_activated_feedback(tool_name: &str) -> String {
    format!("【系统】工具 `{tool_name}` 已按需装载（这不是权限拒绝）；请重新发起刚才这次调用，不要改用其他工具或宣布没有接口。")
}

/// 调用名是旧名／裸名，工具本身在：给出规范名让模型重发，别误报「不可用」。
pub(crate) fn renamed_tool_feedback(used: &str, canonical: &str) -> String {
    format!("【系统】工具 `{used}` 的规范名是 `{canonical}`，请改用该名字重新发起这次调用。")
}

pub(crate) fn deferred_tools_block(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "\n## 按需工具（只列名字，schema 未展开）：{}\n用到其中某个工具时直接按名字调用，系统会自动装载后重试，不需要事先申请。首次调用会先报 `unknown or disallowed tool`：那是装载前的正常提示，不是权限拒绝；随后系统会发来「已按需装载」，看到就原样重发刚才那次调用，不要改用 shell／CLI 代替，也不要因此宣布本轮没有该接口。\n",
        names.join(",")
    )
}

pub(crate) fn denied_tool_feedback(tool_name: &str) -> String {
    format!(
        "【系统】工具 `{tool_name}` 在当前权限策略中被拒绝，请不要调用它；在不使用该工具的前提下继续完成这次回答。"
    )
}

pub(crate) fn missing_tool_feedback(tool_name: &str) -> String {
    format!("【系统】当前系统没有工具 `{tool_name}`，请不要再调用它；改用已可用工具或直接给出无需该工具的回答。")
}

pub(crate) fn unavailable_tool_feedback(tool_name: &str) -> String {
    format!("【系统】工具 `{tool_name}` 在当前会话不可用，请不要调用它；改用已可用工具或直接给出无需该工具的回答。")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_progress_is_a_bare_sentence_without_heading() {
        assert_eq!(SESSION_PROGRESS, "\n\n本轮能直接做完就先调用工具做完，再一次性说结果；不报「在看」「稍等」这类没有进展的话。确实要转后台或等用户决定，再用一句话说清接下来会怎样。");
        assert!(!SESSION_PROGRESS.contains("## "));
    }
}
