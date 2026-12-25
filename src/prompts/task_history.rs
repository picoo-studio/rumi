use crate::ledger::task::TaskRecord;

pub(crate) fn card(record: &TaskRecord) -> String {
    let mut out = format!("任务卡 {}", record.id);
    if !record.title.trim().is_empty() {
        out.push_str(&format!("\n标题：{}", record.title.trim()));
    }
    if !record.goal.trim().is_empty() {
        out.push_str(&format!("\n目标：{}", record.goal.trim()));
    }
    let original = record.original_request.trim();
    if !original.is_empty() && original != record.goal.trim() {
        out.push_str(&format!("\n原始需求：{original}"));
    }
    for update in &record.requirement_updates {
        if !update.text.trim().is_empty() {
            out.push_str(&format!("\n需求更新：{}", update.text.trim()));
        }
    }
    if !record.decisions.is_empty() {
        out.push_str("\n\n已定口径（建卡时绑定的生效版本，按此执行；版本变更先核对）：");
        for pin in &record.decisions {
            out.push_str(&format!(
                "\n- [{}@v{} · {} · {}] {}：{}",
                pin.id,
                pin.revision,
                pin.scope,
                pin.kind.as_str(),
                pin.title.trim(),
                pin.statement.trim()
            ));
        }
    }
    out
}

pub(crate) fn followup(note: &str) -> String {
    format!("追问：{note}")
}

pub(crate) fn confirmation_answer(note: &str) -> String {
    format!("确认回答：{note}")
}

pub(crate) fn incomplete(phase: &str, body: &str) -> String {
    format!("（这一轮未完成：{phase}）\n{body}")
}

pub(crate) fn conclusion(result: &str) -> String {
    format!("当前结论：\n{result}")
}

pub(crate) fn tool_batch<'a>(skipped: usize, tools: impl IntoIterator<Item = &'a str>) -> String {
    let mut body = String::from("执行记录：");
    if skipped > 0 {
        body.push_str(&format!("\n（前 {skipped} 条省略）"));
    }
    for tool in tools {
        body.push_str("\n- ");
        body.push_str(tool);
    }
    body
}
