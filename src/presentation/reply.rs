pub(crate) const REPLY_STYLE: &str = "回复先给结果和下一步，用自然中文。";

/// 回复口径扫描用的内部词与机制名/执行器名表；与 `REPLY_STYLE` 的禁用词保持一致。
/// 纯 ASCII 词按大小写不敏感的词边界匹配，避免误伤更长的普通英文词。
pub(crate) const REPLY_BANNED_TERMS: &[&str] = &[
    "任务卡", "轮次", "交接", "收尾", "结案", "回执", "待拍板", "等你拍板", "自动跟进中", "还没办成", "还没办完",
    "AIDE", "dsh", "copilot", "cron", "defer", "账本", "工作区", "派单", "口径卡", "自动复查",
];

/// 命中回复口径的内部词或裸卡号/定时编号，返回问题项；只供提示，不用于拦截。
pub(crate) fn reply_style_hits(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    let scans = mask_link_destinations_and_urls(text);
    for term in REPLY_BANNED_TERMS {
        let found = if term.bytes().all(|b| b.is_ascii_alphanumeric()) {
            contains_ascii_term(&scans, term)
        } else {
            scans.contains(term)
        };
        if found {
            hits.push(format!("内部词「{term}」"));
        }
    }
    let mut at = 0;
    while at < scans.len() {
        let Some(ch) = scans[at..].chars().next() else {
            break;
        };
        if let Some((end, _)) = super::links::url_at(&scans, at) {
            at = end;
            continue;
        }
        if let Some((end, id)) = super::links::cron_id_at(&scans, at) {
            hits.push(format!("裸定时编号 {id}"));
            at = end;
            continue;
        }
        if let Some((end, id)) = super::links::task_id_at(&scans, at) {
            hits.push(format!("裸卡号 {id}"));
            at = end;
            continue;
        }
        at += ch.len_utf8();
    }
    hits
}

fn ascii_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn contains_ascii_term(text: &str, term: &str) -> bool {
    let haystack = text.as_bytes();
    let needle = term.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let check_left = ascii_word_byte(needle[0]);
    let check_right = ascii_word_byte(needle[needle.len() - 1]);
    let mut at = 0;
    while at + needle.len() <= haystack.len() {
        if haystack[at..at + needle.len()].eq_ignore_ascii_case(needle) {
            let left_ok = !check_left || at == 0 || !ascii_word_byte(haystack[at - 1]);
            let end = at + needle.len();
            let right_ok = !check_right || end == haystack.len() || !ascii_word_byte(haystack[end]);
            if left_ok && right_ok {
                return true;
            }
        }
        at += 1;
    }
    false
}

/// 回复出口只提示不拦截：命中写一条服务日志，不改正文、不拒发。
pub(crate) fn warn_reply_style(text: &str) {
    let hits = reply_style_hits(text);
    if !hits.is_empty() {
        crate::log_err_here(&format!("回复口径提醒（未拦截）：{}", hits.join("；")));
    }
}

/// 把 Markdown 链接目的地与裸 URL 抹成等长空格，避免把链接里的 cron/卡号算成内部词或裸编号。
fn mask_link_destinations_and_urls(text: &str) -> String {
    let masked = mask_link_destinations(text);
    let bytes = masked.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < masked.len() {
        if let Some((end, _)) = super::links::url_at(&masked, at) {
            out.resize(out.len() + (end - at), b' ');
            at = end;
            continue;
        }
        let ch = masked[at..].chars().next().unwrap();
        out.extend_from_slice(&bytes[at..at + ch.len_utf8()]);
        at += ch.len_utf8();
    }
    String::from_utf8(out).unwrap_or(masked)
}

/// 把 Markdown 链接目的地抹成等长空格，避免把 `[标题](rumi-task:卡号)` 里的目的地算成正文。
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
    fn reply_style_is_short_and_scanner_owns_banned_terms() {
        assert!(REPLY_STYLE.contains("结果") && REPLY_STYLE.contains("自然中文"));
        assert!(REPLY_STYLE.len() < 80, "风格句应保持短：{}", REPLY_STYLE.len());
        assert!(!REPLY_STYLE.contains("rumi-task:"));
        for word in [
            "任务卡", "轮次", "交接", "收尾", "结案", "回执", "待拍板", "等你拍板", "自动跟进中", "还没办成",
            "还没办完", "AIDE", "dsh", "copilot", "cron", "defer", "账本", "工作区", "派单", "口径卡",
            "自动复查",
        ] {
            assert!(REPLY_BANNED_TERMS.contains(&word), "扫描词表缺内部词：{word}");
        }
        let mut unique = REPLY_BANNED_TERMS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), REPLY_BANNED_TERMS.len(), "扫描词表有重复词");
        for word in ["在办", "等你决定", "已结束", "会自动复查", "受阻", "有一步没做成", "上次中断"] {
            assert!(!REPLY_STYLE.contains(word), "状态词由展示层负责，不再塞进提示：{word}");
        }
    }

    #[test]
    fn reply_style_hits_terms_and_bare_ids_but_not_links_or_urls() {
        let hits = reply_style_hits("这件事已收尾，卡号 1a2b294b51f-d0d，定时 c-1a2afa0cb9f-1e11");
        assert!(hits.iter().any(|hit| hit.contains("收尾")), "{hits:?}");
        assert!(hits.iter().any(|hit| hit.contains("1a2b294b51f-d0d")), "{hits:?}");
        assert!(hits.iter().any(|hit| hit.contains("c-1a2afa0cb9f-1e11")), "{hits:?}");
        let linked = "看[这件事](rumi-task:1a2b294b51f-d0d)和[巡检](<rumi-cron:c-1a2afa0cb9f-1e11>)，原链接 https://example.com/a-1a2b294b51f-d0d";
        assert!(reply_style_hits(linked).is_empty(), "{:?}", reply_style_hits(linked));
        let cron_url = "看 https://example.com/cron/status 说明";
        assert!(reply_style_hits(cron_url).is_empty(), "{:?}", reply_style_hits(cron_url));
    }

    #[test]
    fn added_mechanism_terms_hit_and_near_misses_stay_quiet() {
        let cases = [
            ("AIDE", "这次交给 AIDE 处理。", "aided 只是普通英文词。"),
            ("dsh", "dsh 已经接过任务。", "handshake 不算独立词。"),
            ("copilot", "交给 copilot 跑编码任务。", "copilots 不算独立词。"),
            ("cron", "cron 到点会触发。", "crony 不算独立词。"),
            ("defer", "用 defer 登记到期复查。", "deference 不算独立词。"),
            ("账本", "账本里记着当前状态。", "这件事记在笔记本上，已经办完。"),
            ("工作区", "工作区路径不对外。", "工作已完成，区域未变。"),
            ("派单", "已派单给执行器。", "事情已经安排好了，不用你动手。"),
            ("口径卡", "口径卡上写着三条规矩。", "按之前说好的口径回答即可。"),
            ("自动复查", "到点会自动复查。", "系统会自动检查一次，不打扰你。"),
        ];
        for (term, hit_text, normal_text) in cases {
            let hits = reply_style_hits(hit_text);
            assert!(
                hits.iter().any(|hit| hit.contains(term)),
                "新增词 {term} 没命中：{:?}",
                hits
            );
            assert!(
                reply_style_hits(normal_text).is_empty(),
                "正常表达被 {term} 误伤：{:?}",
                reply_style_hits(normal_text)
            );
        }
    }

    #[test]
    fn reply_scanner_terms_are_not_duplicated_into_prompt_style() {
        let hits = reply_style_hits("这件事已收尾，回执已写");
        assert!(hits.iter().any(|hit| hit.contains("收尾")));
        assert!(hits.iter().any(|hit| hit.contains("回执")));
        assert!(!REPLY_STYLE.contains("收尾") && !REPLY_STYLE.contains("回执"));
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
