pub(crate) const IMAGE_ONLY_REQUEST: &str = "请识别图片内容";

pub(crate) const SESSION_PROGRESS: &str = "\n\n## 会话进展\n\
调用工具继续工作时，只在已有新证据、遇到实质阻塞或下一步有重要变化时，在工具调用同一轮的公开正文里说一句，让用户知道关键进展。\
没有新信息就只调用工具。不要发开工或等待提醒，不逐个播报工具，不暴露内部推理、工具参数或敏感信息；最终答复照常。";

pub(crate) fn link_mcp_hint(domain: &str, capabilities: &[String], node_id: &str) -> String {
    format!(
        "【系统】执行提示：检测到 {} 链接，请使用 MCP 能力 {} 读取，资源 ID 为 {}，按工具参数填写；若读取失败，须回报 MCP 返回的错误。",
        domain,
        capabilities.join(" / "),
        node_id
    )
}

pub(crate) fn task_result_history_line(task_id: &str, title: &str, text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    format!(
        "任务 {task_id}「{}」有结果：{}（全文在该任务里，追问请在 Mulling 选中该任务）",
        crate::clip_head(title.trim(), 40),
        crate::clip_head(first, 80)
    )
}

pub(crate) fn write_denial(card_id: &str) -> String {
    format!("【系统】写入权已转任务 {card_id}（这一轮让位后只读），改文件请在 {card_id} 里继续")
}

pub(crate) fn followup_message_text(text: &str, max_chars: usize) -> String {
    format!(
        "【执行途中收到的追问】\n{}\n（请结合当前进度处理这条追问，再继续本任务。）",
        crate::clip_head(text.trim(), max_chars)
    )
}

pub(crate) fn tool_activated_feedback(tool_name: &str) -> String {
    format!("【系统】工具 `{tool_name}` 已按需装载，现在可以直接调用它；请重新发起这次调用。")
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
        "\n## 按需工具（只列名字，schema 未展开）：{}\n用到其中某个工具时直接按名字调用，系统会自动装载后重试，不需要事先申请。\n",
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
