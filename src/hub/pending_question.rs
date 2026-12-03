//! 待答记录：rumi 在对话里提问时落一条，「行 / A / 按这个」才有指代可解释。
//!
//! 任务线读不到任何聊天历史（`src/agent/rig_memory.rs` 对 task-/bg- 直接返回空），
//! 所以零上下文任务必须先把问题落到盘上，等用户下一句回来时按记录解释指代。
//! 判定只认「有没有命中的待答记录」，不做长度或关键词猜测：纯寒暄、闲聊都不建卡。
//!
//! 这里只有纯逻辑与落盘：解析对话里的选项式提问、解释用户短回复、写卡片正文。
//! hub 侧接线（何时写、何时命中）在 `super::pending_flow`。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 待答记录的有效期：过了这个时间还没答，就不再拿它解释新消息。
pub(crate) const MAX_AGE_MS: u64 = 30 * 60 * 1000;

/// 最多留几条（新的在前）：这是解释指代用的短期记忆，不长期占磁盘。
const MAX_KEEP: usize = 64;

/// 选项块后面最多允许几行非选项尾巴（比如「推荐 A，代价：…」）。
const MAX_TAIL_LINES: usize = 2;

/// 肯定式短回复：没有标号时按「标了推荐/建议的那条，否则第一条」解释。
const AFFIRMATIVE: [&str; 25] = [
    "行",
    "行吧",
    "好",
    "好的",
    "好嘞",
    "可以",
    "可以啊",
    "对",
    "对的",
    "嗯",
    "嗯嗯",
    "按这个",
    "按这个来",
    "就这个",
    "就这样",
    "这样吧",
    "来吧",
    "继续",
    "听你的",
    "按你说的",
    "定了",
    "就它",
    "中",
    "ok",
    "okay",
];

/// 疑问线索：选项块相邻那行得像个问句，否则只是普通列表，不是待答问题。
const CUES: [&str; 11] = [
    "哪个",
    "哪一个",
    "要不要",
    "还是",
    "选一个",
    "选哪",
    "按哪",
    "要哪",
    "行不行",
    "可以吗",
    "怎么走",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PendingStatus {
    /// 待答：等用户下一句回来解释指代。
    #[default]
    Pending,
    /// 已答：已经转成任务卡，重复回复不再建卡。
    Answered,
    /// 已过期：被同一会话里更新的问题取代，或超过有效期。
    Expired,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PendingOption {
    /// 标号原样保留（`A` / `1`），比较时不区分大小写。
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PendingQuestion {
    pub question_id: String,
    /// 问题内容指纹：同一条记录的稳定标识。
    pub version: String,
    pub prompt: String,
    pub options: Vec<PendingOption>,
    /// `room` 或 `dm:<对端>`。
    pub source_session: String,
    /// 写这条记录的那一轮 job id。
    pub source_turn: String,
    pub asker: String,
    pub created_ms: u64,
    pub status: PendingStatus,
    /// 被选答案，形如 `A（现在做）`。
    pub answer: String,
    /// 转出来的任务卡号。
    pub card_id: String,
}

/// 会话键：房间一个，私信按对端各一个。
pub(crate) fn session_key(room: bool, peer: &str) -> String {
    if room {
        "room".to_string()
    } else {
        format!("dm:{}", peer.trim())
    }
}

/// 一批待答记录：新的在前，只留 `MAX_KEEP` 条。
pub(crate) fn prune(mut rows: Vec<PendingQuestion>) -> Vec<PendingQuestion> {
    rows.sort_by_key(|row| std::cmp::Reverse(row.created_ms));
    rows.truncate(MAX_KEEP);
    rows
}

fn store_path(data: &Path) -> PathBuf {
    data.join("pending-questions.json")
}

pub(crate) fn load(data: &Path) -> Vec<PendingQuestion> {
    let Ok(bytes) = std::fs::read(store_path(data)) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<PendingQuestion>>(&bytes).unwrap_or_default()
}

pub(crate) fn save(data: &Path, rows: &[PendingQuestion]) -> Result<(), String> {
    let rows = prune(rows.to_vec());
    let bytes = serde_json::to_vec(&rows).map_err(|e| format!("序列化待答记录失败: {e}"))?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建待答记录目录失败: {e}"))?;
    let path = store_path(data);
    let tmp = data.join("pending-questions.json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入待答记录失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置待答记录权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存待答记录失败: {e}")
    })
}

/// 问题指纹：FNV-1a，跨进程稳定。
pub(crate) fn version_of(prompt: &str, options: &[PendingOption]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |text: &str| {
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    feed(prompt.trim());
    for option in options {
        feed(&option.id);
        feed(&option.label);
    }
    format!("{hash:016x}")
}

pub(crate) fn question_id(version: &str, created_ms: u64) -> String {
    let head: String = version.chars().take(12).collect();
    format!("{head}:{created_ms:x}")
}

/// 从一轮对话回答里认出「选项式提问」：末尾连续的 ≥2 个带标号的选项 + 相邻问句。
pub(crate) fn parse_question(text: &str) -> Option<(String, Vec<PendingOption>)> {
    let lines: Vec<&str> = text.lines().collect();
    let items: Vec<(usize, Option<PendingOption>)> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| (index, option_line(line)))
        .collect();
    if items.len() < 2 {
        return None;
    }
    // 末尾允许少量非选项尾巴，选项块得贴着结尾。
    let mut last = items.len();
    let mut tail = 0;
    while last > 0 && items[last - 1].1.is_none() {
        if tail >= MAX_TAIL_LINES {
            return None;
        }
        tail += 1;
        last -= 1;
    }
    let mut first = last;
    while first > 0 && items[first - 1].1.is_some() {
        first -= 1;
    }
    if last.saturating_sub(first) < 2 {
        return None;
    }
    let options: Vec<PendingOption> = items[first..last]
        .iter()
        .filter_map(|(_, option)| option.clone())
        .collect();
    let labels: BTreeSet<String> = options
        .iter()
        .map(|option| option.id.to_ascii_lowercase())
        .collect();
    if labels.len() != options.len() {
        return None;
    }
    // 问句在选项块上面或下面；两边都没有疑问线索就只是普通列表。
    let above = first
        .checked_sub(1)
        .map(|index| lines[items[index].0].trim().to_string());
    let below = items
        .get(last)
        .map(|(index, _)| lines[*index].trim().to_string());
    let prompt = above.into_iter().chain(below).find(|line| has_cue(line))?;
    Some((crate::clip_head(&prompt, 300), options))
}

/// 解释用户的短回复：标号直选、带前缀指选、第几个、肯定式。
pub(crate) fn interpret(reply: &str, options: &[PendingOption]) -> Option<usize> {
    if options.is_empty() {
        return None;
    }
    let text = normalize(reply);
    if text.is_empty() || text.chars().count() > 40 {
        return None;
    }
    if let Some(index) = pick_by_label(&text, options) {
        return Some(index);
    }
    for prefix in ["选", "按", "就", "要", "走", "用", "取"] {
        let Some(rest) = text.strip_prefix(prefix) else {
            continue;
        };
        let rest = rest.trim_start_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '项' | '个' | '择' | '案' | '的' | ':' | '：')
        });
        if let Some(index) = pick_by_label(rest, options) {
            return Some(index);
        }
    }
    if let Some(index) = nth_choice(&text) {
        if index < options.len() {
            return Some(index);
        }
    }
    if AFFIRMATIVE.iter().any(|word| *word == text) {
        // 肯定式：标了推荐/建议的优先，否则就是第一个。
        return Some(
            options
                .iter()
                .position(|option| option.label.contains("推荐") || option.label.contains("建议"))
                .unwrap_or(0),
        );
    }
    None
}

/// 卡片正文：原问题、选项、你回的那句、被选答案，四样齐全才能脱离对话执行。
pub(crate) fn card_body(record: &PendingQuestion, reply: &str, picked: &PendingOption) -> String {
    let mut body = String::new();
    body.push_str(
        "【按待答记录转任务】对话里这句回复本身不带上下文，这里按落盘的待答记录解释指代。\n\n",
    );
    body.push_str(&format!(
        "原问题（question_id {}，version {}）：\n",
        record.question_id, record.version
    ));
    body.push_str(&one_paragraph(&record.prompt));
    body.push_str("\n\n选项：\n");
    for option in &record.options {
        body.push_str(&format!("{}. {}\n", option.id, option.label));
    }
    body.push_str(&format!(
        "\n你回的是：「{}」\n",
        crate::clip_head(reply.trim(), 120)
    ));
    body.push_str(&format!("→ 被选答案：{}（{}）\n", picked.id, picked.label));
    body.push_str("\n下一步：\n");
    body.push_str("1. 按上面的被选答案执行，结论写在这张卡里，带落点（文件/提交/卡号）。\n");
    body.push_str("2. 房间原对话不会自动带回：需要更多上下文时以上面的原问题为准。\n");
    body
}

pub(crate) fn card_title(picked: &PendingOption) -> String {
    crate::clip_head(&format!("待答转任务：{}", picked.label), 120)
}

fn one_paragraph(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "（空）".into();
    }
    crate::clip_head(text, 2000)
}

fn pick_by_label(text: &str, options: &[PendingOption]) -> Option<usize> {
    options
        .iter()
        .position(|option| option.id.eq_ignore_ascii_case(text))
}

fn nth_choice(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('第')?;
    let rest = rest.trim_start();
    let digit = rest.chars().next()?;
    let nth = match digit {
        '一' => 1,
        '二' => 2,
        '三' => 3,
        '四' => 4,
        '五' => 5,
        '六' => 6,
        '1'..='9' => digit.to_digit(10)? as usize,
        _ => return None,
    };
    let tail = rest[digit.len_utf8()..].trim_start_matches(['个', '条', '项', '种', ' ']);
    if !tail.trim().is_empty() {
        return None;
    }
    nth.checked_sub(1)
}

fn normalize(reply: &str) -> String {
    let text = reply.trim();
    let text = text.trim_matches([
        ' ', '\t', '「', '」', '『', '』', '“', '”', '"', '\'', '`', '（', '）', '(', ')',
    ]);
    let text = text.trim_end_matches([
        '。', '！', '!', '？', '?', '，', ',', '、', '；', ';', '.', '~', '～', '…',
    ]);
    text.trim().to_ascii_lowercase()
}

fn has_cue(line: &str) -> bool {
    line.ends_with('?') || line.ends_with('？') || CUES.iter().any(|cue| line.contains(cue))
}

fn option_line(line: &str) -> Option<PendingOption> {
    let (id, rest) = split_label(line)?;
    let label = clean_option_text(rest)?;
    Some(PendingOption { id, label })
}

/// 拆出标号：`A.` `B、` `C)` `（D）` `1.` `2）`；其余一律不算选项。
fn split_label(line: &str) -> Option<(String, &str)> {
    let mut text = line.trim();
    text = text.trim_start_matches(['-', '*', '·', '+', ' ', '\t']);
    text = text.trim_start_matches('*').trim_start();
    if let Some(after) = text.strip_prefix(['(', '（']) {
        let end = after.find([')', '）'])?;
        let id = &after[..end];
        if !label_ok(id) {
            return None;
        }
        let rest = after[end..].trim_start_matches([')', '）']);
        return Some((id.to_string(), rest));
    }
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    let mut take = first.len_utf8();
    if first.is_ascii_digit() {
        if let Some((index, next)) = chars.next() {
            if next.is_ascii_digit() {
                take = index + next.len_utf8();
            }
        }
    }
    let id = &text[..take];
    if !label_ok(id) {
        return None;
    }
    let rest = &text[take..];
    let trimmed = rest.trim_start_matches(['.', '、', ')', '）', ':', '：', '．']);
    if trimmed.len() == rest.len() {
        return None;
    }
    Some((id.to_string(), trimmed))
}

/// 标号：单个字母，或 1~2 位数字。
fn label_ok(id: &str) -> bool {
    let len = id.chars().count();
    (len == 1 && id.chars().all(|ch| ch.is_ascii_alphabetic()))
        || ((1..=2).contains(&len) && id.chars().all(|ch| ch.is_ascii_digit()))
}

fn clean_option_text(rest: &str) -> Option<String> {
    let text = rest.trim();
    let text = text.trim_start_matches([' ', '\t', '：', ':', '—', '－', '·']);
    let text = text.trim_end_matches(['*', ' ', '\t']).trim();
    if text.chars().count() < 2 {
        return None;
    }
    Some(crate::clip_head(text, 80))
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUESTION: &str = "两个做法，你选哪个？\nA. 现在就把待答记录做成落盘文件（约 40 分钟）\nB. 先只做解析，落盘以后再补";

    fn options() -> Vec<PendingOption> {
        vec![
            PendingOption {
                id: "A".into(),
                label: "现在就把待答记录做成落盘文件".into(),
            },
            PendingOption {
                id: "B".into(),
                label: "先只做解析".into(),
            },
        ]
    }

    #[test]
    fn options_block_with_question_is_recognised() {
        let (prompt, options) = parse_question(QUESTION).expect("末尾的选项块该被认出来");
        assert!(prompt.contains("选哪个"), "{prompt}");
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].id, "A");
        assert!(options[0].label.starts_with("现在就把待答记录"));
    }

    #[test]
    fn numeric_and_bracket_options_are_recognised() {
        let (prompt, options) =
            parse_question("要走哪条？\n1、改 jobs.rs\n2、改 dispatch.rs").expect("数字标号也要认");
        assert_eq!(options.len(), 2, "{options:?}");
        assert_eq!(options[1].id, "2");
        assert!(prompt.contains("哪条"), "{prompt}");
        let (_, bracketed) =
            parse_question("按哪个来？\n（A）直接改\n（B）先写测试").expect("括号标号也要认");
        assert_eq!(bracketed.len(), 2);
        assert_eq!(bracketed[0].label, "直接改");
    }

    #[test]
    fn plain_bullet_list_is_not_a_question() {
        assert!(
            parse_question("下一步：\n1. 先看落点\n2. 再补测试").is_none(),
            "普通列表不是待答问题"
        );
        assert!(parse_question("行，那我等你消息。").is_none());
        assert!(
            parse_question("A. 只有一条").is_none(),
            "只有一条选项不算选项式提问"
        );
    }

    #[test]
    fn short_reply_resolves_to_the_picked_option() {
        let options = options();
        assert_eq!(interpret("A", &options), Some(0));
        assert_eq!(interpret("b。", &options), Some(1));
        assert_eq!(interpret("选 A", &options), Some(0));
        assert_eq!(interpret("「B」", &options), Some(1));
        assert_eq!(interpret("第二个", &options), Some(1));
        assert_eq!(interpret("按这个", &options), Some(0));
    }

    #[test]
    fn greeting_and_off_topic_do_not_resolve() {
        let options = options();
        for reply in ["hey", "你好呀", "你说是不是", "换个大点的事聊聊", ""] {
            assert_eq!(interpret(reply, &options), None, "{reply}");
        }
    }

    #[test]
    fn affirmative_prefers_the_recommended_option() {
        let options = vec![
            PendingOption {
                id: "A".into(),
                label: "全量重写".into(),
            },
            PendingOption {
                id: "B".into(),
                label: "小步改（推荐）".into(),
            },
        ];
        assert_eq!(interpret("行", &options), Some(1));
    }

    #[test]
    fn card_body_carries_question_options_and_pick() {
        let (prompt, options) = parse_question(QUESTION).unwrap();
        let record = PendingQuestion {
            question_id: "abc:1".into(),
            version: "abc".into(),
            prompt,
            options: options.clone(),
            source_session: "room".into(),
            source_turn: "job-1".into(),
            asker: "fiction-owner".into(),
            created_ms: 1,
            status: PendingStatus::Pending,
            ..Default::default()
        };
        let picked = options[1].clone();
        let body = card_body(&record, "B", &picked);
        assert!(body.contains("选哪个"), "{body}");
        assert!(body.contains("A. 现在就把待答记录"), "{body}");
        assert!(body.contains("B. 先只做解析，落盘以后再补"), "{body}");
        assert!(body.contains("你回的是：「B」"), "{body}");
        assert!(
            body.contains("被选答案：B（先只做解析，落盘以后再补）"),
            "{body}"
        );
        assert_eq!(card_title(&picked), "待答转任务：先只做解析，落盘以后再补");
    }

    #[test]
    fn store_round_trips_and_keeps_newest_first() {
        let data = crate::test_util::scratch();
        let rows: Vec<PendingQuestion> = (0..3)
            .map(|n| PendingQuestion {
                question_id: format!("q{n}"),
                created_ms: n,
                ..Default::default()
            })
            .collect();
        save(&data, &rows).unwrap();
        let loaded = load(&data);
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].question_id, "q2", "新的在前");
        assert!(store_path(&data).exists());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn session_key_separates_room_from_dm() {
        assert_eq!(session_key(true, "fiction-peer"), "room");
        assert_eq!(session_key(false, "fiction-peer"), "dm:fiction-peer");
    }
}
