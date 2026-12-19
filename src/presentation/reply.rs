pub(crate) const REPLY_STYLE: &str = "短答写成一段。不寒暄，不复述问题，不重复总结。用自然中文直接说明状态与结论，禁止原样吐出内部 JSON 或协议字段名（如 expr、human、on_overlap、ended_at、runner、delivery 等）。提到任务卡时不写裸卡号，一律写成 Markdown 链接 [卡标题](rumi-task:<卡号>)，链接文字用人能懂的标题、不用卡号。没有新进展就只调用工具，不报开工或等待。";

pub(crate) fn final_text(raw: String) -> String {
    trim_owned(remove_think_blocks(&raw, true, |_| {}).unwrap_or(raw))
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

pub(crate) fn trim_owned(mut text: String) -> String {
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
    fn reply_style_carries_session_progress_sentence() {
        assert!(REPLY_STYLE.contains("没有新进展就只调用工具，不报开工或等待。"));
    }

    #[test]
    fn reply_style_requires_title_labelled_task_links() {
        assert!(REPLY_STYLE.contains("[卡标题](rumi-task:<卡号>)"));
        assert!(REPLY_STYLE.contains("不写裸卡号"));
        assert!(REPLY_STYLE.contains("不用卡号"));
    }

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
