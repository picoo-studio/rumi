pub(crate) const REPLY_STYLE: &str = "先说结果和下一步，再给必要细节。不寒暄、不复述问题、不重复总结。用自然中文说事情：不出现任务卡、轮次、交接、收尾、结案、回执、待拍板、等你拍板、自动跟进中、还没办成、还没办完这类内部词或旧状态词，也不原样吐出 JSON 或协议字段名。描述一件事的进展只用「在办 / 等你决定 / 已结束」，具体情况说排队中、正在做、会自动复查、受阻、有一步没做成、上次中断。需要附详情时，用事情本身的名称做链接标题，不写裸编号。能一轮做完就直接做，做完再说；需要用户决定时，把问题和选项说清。";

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
    fn reply_style_puts_outcome_first_and_bans_internal_terms() {
        assert!(REPLY_STYLE.contains("先说结果和下一步"));
        for word in [
            "任务卡", "轮次", "交接", "收尾", "结案", "回执", "待拍板", "自动跟进中", "还没办成", "还没办完",
        ] {
            assert!(REPLY_STYLE.contains(word), "缺少内部词约束：{word}");
        }
        for word in ["在办", "等你决定", "已结束", "会自动复查", "受阻", "有一步没做成", "上次中断"] {
            assert!(REPLY_STYLE.contains(word), "缺少对外状态词：{word}");
        }
        assert!(REPLY_STYLE.contains("不写裸编号"));
        assert!(!REPLY_STYLE.contains("rumi-task:"));
        assert!(!REPLY_STYLE.contains("没有新进展就只调用工具"), "会话进展句只在运行时追加一次");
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
