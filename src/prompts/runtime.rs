pub(crate) const IMAGE_ONLY_REQUEST: &str = "请识别图片内容";

pub(crate) fn link_mcp_hint(domain: &str, capabilities: &[String], node_id: &str) -> String {
    format!(
        "执行提示：检测到 {} 链接，请使用 MCP 能力 {} 读取，参数填写 nodeId={}；若读取失败，须回报 MCP 返回的错误码。",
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
        "任务 {task_id}「{}」有结果：{}（全文在该任务里，追问请在 Ruminations 选中该任务）",
        crate::clip_head(title.trim(), 40),
        crate::clip_head(first, 80)
    )
}

pub(crate) fn write_denial(card_id: &str) -> String {
    format!("写入权已转任务 {card_id}（这一轮让位后只读），改文件请在 {card_id} 里继续")
}

pub(crate) fn followup_message_text(text: &str, max_chars: usize) -> String {
    format!(
        "【执行途中收到的追问】\n{}\n（请结合当前进度处理这条追问，再继续本任务。）",
        crate::clip_head(text.trim(), max_chars)
    )
}

pub(crate) fn mind_document_hint(reader: &str, ids: &str) -> String {
    format!(
        "\n执行提示：需要读取本轮 Mind 文档时，先调用 `{reader}`，每次在 `resourceId` 填一个文档 ID：{ids}。读取失败就回报工具错误，不要改派 AIDE。"
    )
}

pub(crate) fn tool_activated_feedback(tool_name: &str) -> String {
    format!("工具 `{tool_name}` 已按需装载，现在可以直接调用它；请重新发起这次调用。")
}

pub(crate) fn deferred_tools_block(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "\n# 按需工具（只列名字，schema 未展开）：{}\n用到其中某个工具时直接按名字调用，系统会自动装载后重试，不需要事先申请。\n",
        names.join(",")
    )
}

pub(crate) fn denied_tool_feedback(tool_name: &str) -> String {
    format!(
        "工具 `{tool_name}` 在当前权限策略中被拒绝，请不要调用它；在不使用该工具的前提下继续完成这次回答。"
    )
}

pub(crate) fn missing_tool_feedback(tool_name: &str) -> String {
    format!("当前系统没有工具 `{tool_name}`，请不要再调用它；改用已可用工具或直接给出无需该工具的回答。")
}

pub(crate) fn unavailable_tool_feedback(tool_name: &str) -> String {
    format!("工具 `{tool_name}` 在当前会话不可用，请不要调用它；改用已可用工具或直接给出无需该工具的回答。")
}
