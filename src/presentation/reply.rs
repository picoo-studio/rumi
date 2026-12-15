pub(crate) const REPLY_STYLE: &str = "\
面向用户的回复先给答案、结论或实际状态。没查实就直说；区分已发生的事实、推断和建议。\
短答直接写成一段，不加标题、寒暄或复述。内容多时先分段，并列要点才用单层 `-` 列表，只有顺序有意义时才编号。\
段落与列表之间留空行；只用少量加粗标重点。命令和标识符用行内反引号，多行代码用围栏；不要把整条回复套进围栏。\
不默认加表格或多级标题，不重复总结；仅在确实需要时给下一步。用户明确指定格式时按其要求。";

pub(crate) fn final_text(raw: String) -> String {
    trim_owned(remove_think_blocks(&raw, true, |_| {}).unwrap_or(raw))
}

pub(crate) fn dws_preview(
    recipient: &str,
    organization: &str,
    content: &str,
    confirm: &str,
) -> String {
    let body = content
        .split('\n')
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "钉钉消息待确认 · {recipient}（{organization}）\n\n{body}\n\n\
         确认发送：把下面这行发到当前聊天。\n\n`{confirm}`"
    )
}

pub(crate) fn split_reasoning(raw: &str) -> (Vec<String>, String) {
    let mut reasoning = Vec::new();
    let prose = remove_think_blocks(raw, false, |block| {
        let block = block.trim();
        if !block.is_empty() {
            reasoning.push(block.to_owned());
        }
    });
    (
        reasoning,
        prose.map_or_else(|| raw.trim().to_owned(), trim_owned),
    )
}

fn trim_owned(mut text: String) -> String {
    text.truncate(text.trim_end().len());
    let start = text.len() - text.trim_start().len();
    if start != 0 {
        drop(text.drain(..start));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_markdown_reply_reuses_its_buffer_after_trimming() {
        let raw = String::from("\u{3000}**已核对**\n\n| 项目 | 状态 |\n");
        let buffer = raw.as_ptr();
        let answer = final_text(raw);
        assert_eq!(answer, "**已核对**\n\n| 项目 | 状态 |");
        assert_eq!(answer.as_ptr(), buffer);
    }

    #[test]
    fn final_reply_and_log_preserve_their_unclosed_block_behavior() {
        let raw = " 前文<think> 第一段 </think>正文<think></think><think>末段 ";
        assert_eq!(final_text(raw.to_owned()), "前文正文<think>末段");
        assert_eq!(
            split_reasoning(raw),
            (vec!["第一段".into(), "末段".into()], "前文正文".into())
        );
    }
}

fn remove_think_blocks(
    raw: &str,
    keep_unclosed: bool,
    mut on_thought: impl FnMut(&str),
) -> Option<String> {
    let mut prose = None::<String>;
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once("<think>") {
        match after.split_once("</think>") {
            Some((thought, tail)) => {
                prose.get_or_insert_with(String::new).push_str(before);
                on_thought(thought);
                rest = tail;
            }
            None if keep_unclosed => break,
            None => {
                prose.get_or_insert_with(String::new);
                on_thought(after);
                rest = before;
                break;
            }
        }
    }
    prose.map(|mut text| {
        text.push_str(rest);
        text
    })
}
