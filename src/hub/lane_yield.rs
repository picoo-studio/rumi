//! 对话 lane 让位：新消息到达时，把正在跑的那一轮快照成一张任务卡。
//!
//! 这里只放「怎么把本轮现场写成一张自解释的卡」这一层纯逻辑，不碰调度与网络。
//! 快照由 hub 侧生成，不调模型写摘要——摘要本身要一次模型调用，仍然堵 lane。
//!
//! 交接卡必须能脱离对话历史单独执行：任务线读不到任何聊天历史
//! （`src/agent/rig_memory.rs` 对 task-/bg- 直接返回空），所以目标、已产出的
//! 事实（带落点）、下一步与「不要重跑已完成部分」都要落进正文。

/// hub 把「让位」投给执行进程时复用的追问通道，用这个 id 前缀区分。
///
/// 复用 `ServerMsg::Followup` 而不是加协议变体：老执行端收到不认识的 id 也只会
/// 当成一条普通追问插进去，不会崩。
pub(crate) const YIELD_ID_PREFIX: &str = "yield:";

/// 交接卡在任务记录里的提交号前缀：后面跟着被让位那一轮的 job id。
///
/// 释放时机靠它判定：这张卡的 job id 能追到老 job，老 job 收口了才放卡跑。
pub(crate) const SUBMISSION_PREFIX: &str = "lane-yield:";

/// 从提交号取出被让位那一轮的 job id。
pub(crate) fn yielded_job_of(submission_id: &str) -> Option<&str> {
    let job_id = submission_id.strip_prefix(SUBMISSION_PREFIX)?;
    (!job_id.is_empty()).then_some(job_id)
}

/// 正文里「已完成事实」一段的首尾标记：释放时按最新工具事件整段重写。
const FACTS_HEAD: &str = "\n\n已完成事实（带落点，可核对）：\n";
const NEXT_HEAD: &str = "\n下一步：\n";

/// 事实行上限：卡要能一眼看完，超出的落点让接手者自己去翻日志。
const MAX_FACTS: usize = 12;

/// 让位快照的输入：被让位那一轮的目标、已产出的事实行、打断它的新消息。
pub(crate) struct LaneSnapshot<'a> {
    pub(crate) goal: &'a str,
    pub(crate) facts: &'a [String],
    pub(crate) new_message: &'a str,
}

/// 从工具事件里挑出「带落点」的事实行。
///
/// 判据只看有没有可核对的位置：文件路径、提交号、任务卡号、AIDE 会话号、笔记名。
/// 纯叙述性的进度行不带落点，写进卡也没法核对，直接丢掉——卡片体积有限，宁缺勿滥。
/// 但漏一个落点的代价是接手者重做一遍（实测过 AIDE 里建出两个会话），所以宁可多列。
pub(crate) fn landed_facts(lines: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in lines.iter().map(|line| line.trim()) {
        if line.is_empty() || !has_landing(line) {
            continue;
        }
        let clipped = crate::clip_head(line, 200);
        if !out.iter().any(|seen| seen == &clipped) {
            out.push(clipped);
        }
        if out.len() >= MAX_FACTS {
            break;
        }
    }
    out
}

fn has_landing(line: &str) -> bool {
    line.split_whitespace().any(|raw| {
        // 括号后面多是附注（会话标题、备注），落点只认括号前那一段：
        // `SES_2129490995644076032（自助餐卡点）` 的落点是会话号本身。
        let raw = raw
            .split(['（', '(', '【', '「', '《'])
            .next()
            .unwrap_or(raw);
        let token = raw.trim_matches(|ch: char| {
            matches!(
                ch,
                '`' | '\''
                    | '"'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | ','
                    | ';'
                    | ':'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '！'
                    | '？'
                    | '、'
                    | '。'
                    | '，'
                    | '；'
                    | '：'
            )
        });
        is_path(token)
            || is_commit(token)
            || is_card_id(token)
            || is_aide_session(token)
            || is_note_name(token)
    })
}

/// 路径：带 `/`，且有字母或数字，排除 URL。
fn is_path(token: &str) -> bool {
    token.contains('/')
        && token.chars().any(|ch| ch.is_alphanumeric())
        && !token.starts_with("http://")
        && !token.starts_with("https://")
}

/// 提交号：7 到 40 位十六进制，且至少一位数字。
fn is_commit(token: &str) -> bool {
    let len = token.chars().count();
    (7..=40).contains(&len)
        && token.chars().all(|ch| ch.is_ascii_hexdigit())
        && token.chars().any(|ch| ch.is_ascii_digit())
}

/// 任务卡号：`1a23976b053-46b` 这种 `<十位以上十六进制>-<1~8 位后缀>`。
///
/// 尾段位数不定：`nid()` 用 `{:x}` 打尾段，1 位（如 `1a24afafa07-e`）到 4 位都出现过。
/// 按 2~4 位卡会把 1 位那批判成非卡号，一句话里点名这类卡就跟没点名一样。
pub(crate) fn is_card_id(token: &str) -> bool {
    let mut parts = token.split('-');
    let (Some(head), Some(tail), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    head.chars().count() >= 10
        && head.chars().all(|ch| ch.is_ascii_hexdigit())
        && (1..=8).contains(&tail.chars().count())
        && tail.chars().all(|ch| ch.is_ascii_alphanumeric())
}

/// AIDE 会话号：`SES_` + 至少 6 位数字。建会话是不留文件、不留提交的写操作，
/// 会话号就是它唯一的落点——漏了它接手者会再建一个。
fn is_aide_session(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("SES_") else {
        return false;
    };
    rest.chars().count() >= 6 && rest.chars().all(|ch| ch.is_ascii_digit())
}

/// 笔记名：`R-`／`P-`／`A-`／`Archive-` 打头，名字非空且不像路径。
///
/// `rumi_note write` 同样不留提交，笔记名是它唯一可核对的落点。
fn is_note_name(token: &str) -> bool {
    let rest = ["Archive-", "R-", "P-", "A-"]
        .iter()
        .find_map(|prefix| token.strip_prefix(prefix));
    let Some(rest) = rest else {
        return false;
    };
    let rest = rest.trim();
    !rest.is_empty()
        && token.len() <= 120
        && !rest.contains('/')
        && !rest.contains(":")
        && rest.chars().any(|ch| !ch.is_ascii_digit())
}

/// 交接卡正文：目标 / 已完成事实 / 下一步 / 不要重跑，四段齐全才算自解释。
pub(crate) fn card_body(snapshot: &LaneSnapshot<'_>) -> String {
    let mut body = String::new();
    body.push_str("【对话 lane 让位交接】房间来了新消息，这一轮从这里接手继续。\n\n");
    body.push_str("目标（被让位的那一轮）：\n");
    body.push_str(&one_paragraph(snapshot.goal));
    body.push_str(FACTS_HEAD);
    body.push_str(&facts_block(snapshot.facts));
    body.push_str(NEXT_HEAD);
    body.push_str("1. 先按上面的落点核对现状，再接着做没做完的部分。\n");
    body.push_str(
        "2. 不要重跑已完成部分：上面的路径、提交号、卡号、AIDE 会话号、笔记名就是已经落盘的东西。\n",
    );
    body.push_str(
        "3. 已发出但结果还没回来的工具调用不算完成：先去工具日志核对它到底落了什么，再决定要不要重做。\n",
    );
    body.push_str("4. 结论写在这张卡里；房间原对话已另起一轮，不会自动带回。\n");
    body.push_str("\n打断它的新消息（对话线已另起一轮处理，不要在这里重复回答）：\n");
    body.push_str(&one_paragraph(snapshot.new_message));
    body
}

/// 已完成事实一段的正文（首尾换行由调用方那对标记负责）。
fn facts_block(facts: &[String]) -> String {
    let mut block = String::new();
    if facts.is_empty() {
        block.push_str(
            "- （这一轮还没产出可核对的落点：没有提交号、没有带路径的文件、没有卡号、没有 AIDE 会话号、没有笔记名）\n",
        );
        return block;
    }
    for fact in facts {
        block.push_str("- ");
        block.push_str(fact);
        block.push('\n');
    }
    block
}

/// 释放时按最新工具事件重写「已完成事实」那一段，正文其余部分一字不动。
///
/// 快照发生在被打断的那一刻，老 job 手上那个工具调用还没回来；等它收口之后再算
/// 一次，落点才齐（AIDE 会话号、笔记名都是这一步才补上的）。找不到那一段就原样
/// 返回，不去猜别人的正文结构。
pub(crate) fn refresh_facts(body: &str, facts: &[String]) -> String {
    let Some(start) = body.find(FACTS_HEAD) else {
        return body.to_string();
    };
    let after = start + FACTS_HEAD.len();
    let Some(tail) = body[after..].find(NEXT_HEAD) else {
        return body.to_string();
    };
    let mut out = String::with_capacity(body.len());
    out.push_str(&body[..after]);
    out.push_str(&facts_block(facts));
    out.push_str(&body[after + tail..]);
    out
}

/// 卡标题：目标的第一行，够短能上板面。
pub(crate) fn card_title(goal: &str) -> String {
    let head = crate::first_line(goal);
    let head = if head.trim().is_empty() {
        goal.trim()
    } else {
        head.trim()
    };
    if head.is_empty() {
        return "（空）".into();
    }
    crate::clip_head(head, 120)
}

fn one_paragraph(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "（空）".into();
    }
    crate::clip_head(text, 2000)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 尾段 1／2／4／5 位都要认：1 位是历史上被漏掉的那档（`1a24afafa07-e`）。
    #[test]
    fn card_id_accepts_short_tail() {
        for id in [
            "1a24afafa07-e",
            "1a23976b053-1f",
            "1a23976b053-46b",
            "1a24b25578f-156",
            "1a23976b053-46b0e",
            "1a23976b053-deadbeef",
        ] {
            assert!(is_card_id(id), "{id} 应判为卡号");
        }
    }

    #[test]
    fn card_id_rejects_other_shapes() {
        for token in [
            "",
            "-e",
            "1a24afafa-e",
            "1a23976b053-",
            "1a23976b053-46b0e1f9a",
            "1a23976b053-46b-2",
            "zzzzzzzzzzz-e",
            "1a23976b053-46_",
        ] {
            assert!(!is_card_id(token), "{token} 不应判为卡号");
        }
    }
}
