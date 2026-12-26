pub(crate) const REPLY_STYLE: &str = "先说结果和下一步，再给必要细节。不寒暄、不复述问题、不重复总结。用自然中文说事情：不出现任务卡、轮次、交接、收尾、结案、回执、待拍板、等你拍板、自动跟进中、还没办成、还没办完这类内部词或旧状态词，也不原样吐出 JSON 或协议字段名。描述一件事的进展只用「在办 / 等你决定 / 已结束」，具体情况说排队中、正在做、会自动复查、受阻、有一步没做成、上次中断。需要附详情时，用事情本身的名称做链接标题，不写裸编号。一段能说完不拆条，不铺过程、路径、函数名；不在文末附核实行。能一轮做完就直接做，做完再说；需要用户决定时，把问题和选项说清。";

/// 回复口径扫描用的内部词表；与 `REPLY_STYLE` 的禁用词保持一致。
pub(crate) const REPLY_BANNED_TERMS: &[&str] = &[
    "任务卡", "轮次", "交接", "收尾", "结案", "回执", "待拍板", "等你拍板", "自动跟进中", "还没办成", "还没办完",
];

/// 命中回复口径的内部词或裸卡号/定时编号，返回问题项；只供提示，不用于拦截。
pub(crate) fn reply_style_hits(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for term in REPLY_BANNED_TERMS {
        if text.contains(term) {
            hits.push(format!("内部词「{term}」"));
        }
    }
    let masked = mask_link_destinations(text);
    let mut at = 0;
    while at < masked.len() {
        let Some(ch) = masked[at..].chars().next() else {
            break;
        };
        if let Some((end, _)) = super::links::url_at(&masked, at) {
            at = end;
            continue;
        }
        if let Some((end, id)) = super::links::cron_id_at(&masked, at) {
            hits.push(format!("裸定时编号 {id}"));
            at = end;
            continue;
        }
        if let Some((end, id)) = super::links::task_id_at(&masked, at) {
            hits.push(format!("裸卡号 {id}"));
            at = end;
            continue;
        }
        at += ch.len_utf8();
    }
    hits
}

/// 回复出口只提示不拦截：命中写一条服务日志，不改正文、不拒发。
pub(crate) fn warn_reply_style(text: &str) {
    let hits = reply_style_hits(text);
    if !hits.is_empty() {
        crate::log_err_here(&format!("回复口径提醒（未拦截）：{}", hits.join("；")));
    }
}

/// 把 Markdown 链接目的地抹成等长空格，避免把 `[标题](rumi-task:卡号)` 里的卡号算成裸编号。
fn mask_link_destinations(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b']' && bytes.get(i + 1) == Some(&b'(') {
            out.push(b']');
            out.push(b'(');
            i += 2;
            while i < bytes.len() && bytes[i] != b')' {
                let ch = text[i..].chars().next().unwrap();
                for _ in 0..ch.len_utf8() {
                    out.push(b' ');
                }
                i += ch.len_utf8();
            }
            if i < bytes.len() {
                out.push(b')');
                i += 1;
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        for _ in 0..ch.len_utf8() {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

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
    fn reply_style_hits_terms_and_bare_ids_but_not_links_or_urls() {
        let hits = reply_style_hits("这件事已收尾，卡号 1a2b294b51f-d0d，定时 c-1a2afa0cb9f-1e11");
        assert!(hits.iter().any(|hit| hit.contains("收尾")), "{hits:?}");
        assert!(hits.iter().any(|hit| hit.contains("1a2b294b51f-d0d")), "{hits:?}");
        assert!(hits.iter().any(|hit| hit.contains("c-1a2afa0cb9f-1e11")), "{hits:?}");
        let linked = "看[这件事](rumi-task:1a2b294b51f-d0d)和[巡检](<rumi-cron:c-1a2afa0cb9f-1e11>)，原链接 https://example.com/a-1a2b294b51f-d0d";
        assert!(reply_style_hits(linked).is_empty(), "{:?}", reply_style_hits(linked));
    }

    #[test]
    fn reply_banned_terms_stay_in_sync_with_reply_style() {
        for term in REPLY_BANNED_TERMS {
            assert!(REPLY_STYLE.contains(term), "回复口径缺少内部词约束：{term}");
        }
        assert!(REPLY_STYLE.contains("不在文末附核实行"));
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
