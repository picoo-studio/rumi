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
/// 判据只看有没有可核对的位置：文件路径、提交号、任务卡号。纯叙述性的进度行
/// 不带落点，写进卡也没法核对，直接丢掉——卡片体积有限，宁缺勿滥。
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
    line.split_whitespace().any(|token| {
        let token = token.trim_matches(|ch: char| {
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
                    | '。'
                    | '，'
                    | '；'
                    | '：'
            )
        });
        is_path(token) || is_commit(token) || is_card_id(token)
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

/// 任务卡号：`1a23976b053-46b` 这种 `<十位以上十六进制>-<2~4 位后缀>`。
pub(crate) fn is_card_id(token: &str) -> bool {
    let mut parts = token.split('-');
    let (Some(head), Some(tail), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    head.chars().count() >= 10
        && head.chars().all(|ch| ch.is_ascii_hexdigit())
        && (2..=4).contains(&tail.chars().count())
        && tail.chars().all(|ch| ch.is_ascii_alphanumeric())
}

/// 交接卡正文：目标 / 已完成事实 / 下一步 / 不要重跑，四段齐全才算自解释。
pub(crate) fn card_body(snapshot: &LaneSnapshot<'_>) -> String {
    let mut body = String::new();
    body.push_str("【对话 lane 让位交接】房间来了新消息，这一轮从这里接手继续。\n\n");
    body.push_str("目标（被让位的那一轮）：\n");
    body.push_str(&one_paragraph(snapshot.goal));
    body.push_str("\n\n已完成事实（带落点，可核对）：\n");
    if snapshot.facts.is_empty() {
        body.push_str("- （这一轮还没产出可核对的落点：没有提交号、没有文件、没有卡号）\n");
    } else {
        for fact in snapshot.facts {
            body.push_str("- ");
            body.push_str(fact);
            body.push('\n');
        }
    }
    body.push_str("\n下一步：\n");
    body.push_str("1. 先按上面的落点核对现状，再接着做没做完的部分。\n");
    body.push_str("2. 不要重跑已完成部分：上面的路径、提交号、卡号就是已经落盘的东西。\n");
    body.push_str("3. 结论写在这张卡里；房间原对话已另起一轮，不会自动带回。\n");
    body.push_str("\n打断它的新消息（对话线已另起一轮处理，不要在这里重复回答）：\n");
    body.push_str(&one_paragraph(snapshot.new_message));
    body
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

