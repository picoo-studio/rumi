/// 改编辑器前的拆解。文案在 src/prompt.rs。数据目录 intent.txt 非空则覆盖，下一轮生效。
pub(crate) const BUILTIN: &str = crate::prompt::INTENT;

pub(crate) fn brief() -> String {
    brief_from(crate::data_dir())
}

pub(crate) fn brief_from(dir: Option<&std::path::Path>) -> String {
    dir.and_then(read_override)
        .unwrap_or_else(|| BUILTIN.to_string())
}

fn read_override(dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("intent.txt")).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// Whether an @rumi line is asking to change the editor, before any tool runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intent {
    Edit,
    Chat,
    Unclear,
}

pub enum Act {
    Reply(String),
    Edit {
        ack: String,
    },
    /// 不改。不要向用户解释这个判断。
    Chat,
}

pub fn parse(text: &str) -> Intent {
    let t = text.trim();
    if t.is_empty() || refuses(t) {
        return Intent::Chat;
    }
    if edit_verb(t) || t.contains("自我完善") || t.contains("自己改") {
        return Intent::Edit;
    }
    if defect(t) || maybe(t) {
        return Intent::Unclear;
    }
    Intent::Chat
}

pub fn needs_confirm(intent: Intent) -> bool {
    matches!(intent, Intent::Edit | Intent::Unclear)
}

/// Model text is untrusted. No parseable EDIT, or a reply that backs off, never edits.
/// 不改时不向用户解释这个判断。
pub fn decide(raw: &str, may_edit: bool, asker: &str) -> Act {
    let Some((edit, reply)) = parse_verdict(raw) else {
        return Act::Chat;
    };
    if !edit || reply_refuses(&reply) {
        return chat_or_reply(asker, &reply);
    }
    if !may_edit {
        return Act::Reply(address(
            asker,
            "这是改编辑器行为，你没有修改权限，我不动代码。",
        ));
    }
    let ack = if reply.is_empty() {
        "收到。这是改编辑器行为，我开始改，改完通知你。"
    } else {
        reply.as_str()
    };
    Act::Edit {
        ack: address(asker, ack),
    }
}

pub fn done_notice(asker: &str, summary: &str) -> String {
    let body = summary.trim();
    if body.is_empty() {
        return address(asker, "改完了");
    }
    address(asker, &format!("改完了。{body}"))
}

pub fn fail_notice(asker: &str, err: &str) -> String {
    address(asker, &format!("这轮没改成。{}", clip(err.trim(), 48)))
}

/// Second line while another rumi turn is still running.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Steer {
    /// Unrelated, or just a follow-up. The first turn keeps going.
    Follow,
    /// Change what the first turn is doing.
    Alter,
    /// Stop the first turn.
    Halt,
}

pub fn steer_local(text: &str) -> Option<Steer> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if halt_line(t) {
        return Some(Steer::Halt);
    }
    if alter_line(t) {
        return Some(Steer::Alter);
    }
    if follow_line(t) {
        return Some(Steer::Follow);
    }
    None
}

pub fn parse_steer(raw: &str) -> Steer {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let token = first
        .split(|c: char| c.is_whitespace() || c == '：' || c == ':')
        .next()
        .unwrap_or("");
    let token = token.trim_matches(|c: char| c == '。' || c == '，' || c == ',');
    match token.to_ascii_lowercase().as_str() {
        "halt" | "stop" => Steer::Halt,
        "alter" | "change" => Steer::Alter,
        "follow" | "continue" => Steer::Follow,
        _ => match token {
            "停" => Steer::Halt,
            "改" => Steer::Alter,
            "续" => Steer::Follow,
            _ => Steer::Follow,
        },
    }
}

pub fn halt_notice(asker: &str, prior: &str) -> String {
    address(asker, &format!("停了。前一段走到：{}。", where_at(prior)))
}

pub fn alter_ack(asker: &str, prior: &str) -> String {
    address(
        asker,
        &format!(
            "前一段走到：{}。这句是改，前一段停，按这句来。",
            where_at(prior)
        ),
    )
}

pub fn hold_notice(asker: &str, prior: &str) -> String {
    address(
        asker,
        &format!(
            "这句想改前一段，你没有修改权限，前一段继续。走到：{}。",
            where_at(prior)
        ),
    )
}

fn where_at(prior: &str) -> String {
    let prior = prior.trim();
    if prior.is_empty() {
        "刚开始".into()
    } else {
        clip(prior, 32)
    }
}

fn parse_verdict(raw: &str) -> Option<(bool, String)> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let mut parts = first.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let inline = parts.next().unwrap_or("").trim();
    let edit = match norm(head).as_str() {
        "edit" => true,
        "chat" => false,
        _ => return None,
    };
    let mut reply = String::new();
    if !inline.is_empty() {
        reply.push_str(inline);
    }
    for line in lines {
        if !reply.is_empty() {
            reply.push('\n');
        }
        reply.push_str(line);
    }
    Some((edit, reply))
}

fn address(asker: &str, reply: &str) -> String {
    let reply = reply.trim();
    if asker.is_empty() || reply.starts_with(asker) {
        reply.to_string()
    } else {
        format!("{asker}，{reply}")
    }
}

fn clip(s: &str, n: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= n {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn norm(s: &str) -> String {
    s.trim_matches(|c: char| !c.is_ascii_alphabetic())
        .to_ascii_lowercase()
}

fn refuses(t: &str) -> bool {
    [
        "不要改",
        "别改",
        "先别动",
        "不要动代码",
        "先不要改",
        "先不改",
    ]
    .iter()
    .any(|s| t.contains(s))
}

fn edit_verb(t: &str) -> bool {
    [
        "修改",
        "修复",
        "修正",
        "调整",
        "优化",
        "重构",
        "完善",
        "实现",
        "添加",
        "加上",
        "加个",
        "新增",
        "删除",
        "去掉",
        "移除",
        "换成",
        "替换",
        "禁用",
        "补上",
        "补一下",
        "改成",
        "改下",
        "改一下",
        "改改",
        "修一下",
        "修好",
        "改掉",
        "修掉",
        "改进",
    ]
    .iter()
    .any(|s| t.contains(s))
        || t.contains('改')
        || t.contains('修')
}

fn defect(t: &str) -> bool {
    [
        "bug",
        "BUG",
        "报错",
        "失效",
        "坏了",
        "不对",
        "有问题",
        "异常",
        "没反应",
        "不能用",
        "点不动",
    ]
    .iter()
    .any(|s| t.contains(s))
}

fn maybe(t: &str) -> bool {
    ["处理一下", "弄一下", "看一下代码", "检查一下", "帮我看"]
        .iter()
        .any(|s| t.contains(s))
}

fn halt_line(t: &str) -> bool {
    [
        "停下",
        "停止",
        "别做了",
        "不要做了",
        "取消",
        "终止",
        "算了",
        "别改了",
        "不要改了",
        "停掉",
    ]
    .iter()
    .any(|s| t.contains(s))
        || t == "停"
        || t.starts_with("停 ")
        || t.starts_with("停，")
        || t.starts_with("停。")
}

fn alter_line(t: &str) -> bool {
    ["改成", "换成", "改为", "重来", "换个", "不是这个", "方向错"]
        .iter()
        .any(|s| t.contains(s))
}

fn follow_line(t: &str) -> bool {
    ["继续", "接着", "然后呢", "走到哪", "进度"]
        .iter()
        .any(|s| t.contains(s))
}

fn reply_refuses(reply: &str) -> bool {
    ["不改", "不会改", "不能改", "先不改", "不动代码", "先不动"]
        .iter()
        .any(|s| reply.contains(s))
}

fn narrates_no_edit(reply: &str) -> bool {
    [
        "只解释",
        "只回复",
        "只回话",
        "不改仓库",
        "不是改编辑器",
        "没解析成",
    ]
    .iter()
    .any(|s| reply.contains(s))
}

/// 丢掉「这次不改」这类说明。剩下的才是回应。
fn keep_answer(reply: &str) -> String {
    let mut out = String::new();
    for clause in
        reply.split_inclusive(|c| matches!(c, '。' | '！' | '？' | '；' | '\n' | '!' | '?' | ';'))
    {
        let t = clause.trim();
        if t.is_empty() || reply_refuses(t) || narrates_no_edit(t) {
            continue;
        }
        out.push_str(t);
    }
    out.trim()
        .trim_end_matches(['；', ';', '，', ','])
        .trim()
        .to_string()
}

fn chat_or_reply(asker: &str, reply: &str) -> Act {
    let kept = keep_answer(reply);
    if kept.is_empty() {
        Act::Chat
    } else {
        Act::Reply(address(asker, &kept))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_edit_from_talk() {
        assert_eq!(parse("把光标改成块状"), Intent::Edit);
        assert_eq!(parse("回车发送有问题，修一下"), Intent::Edit);
        assert_eq!(parse("自我完善一下补全"), Intent::Edit);
        assert_eq!(parse("回车有问题"), Intent::Unclear);
        assert_eq!(parse("帮我看一下代码"), Intent::Unclear);
        assert_eq!(parse("你好"), Intent::Chat);
        assert_eq!(parse("光标为什么是细的"), Intent::Chat);
        assert_eq!(parse("写一首诗"), Intent::Chat);
        assert_eq!(parse("不要改这个"), Intent::Chat);
        assert_eq!(parse(""), Intent::Chat);
    }

    #[test]
    fn decide_edits_only_on_confirmed_grant() {
        match decide("EDIT\n收到，我改光标", true, "永杰") {
            Act::Edit { ack } => assert!(ack.starts_with("永杰"), "{ack}"),
            Act::Reply(s) => panic!("{s}"),
            Act::Chat => panic!("chat"),
        }
        assert!(matches!(
            decide("EDIT\n我来改", false, "bob"),
            Act::Reply(s) if s.contains("没有修改权限")
        ));
        assert!(matches!(
            decide("CHAT\n这句只是问问", true, "bob"),
            Act::Reply(_)
        ));
        assert!(matches!(decide("EDIT\n先不改", true, "bob"), Act::Chat));
        assert!(matches!(decide("我随便说说", true, "bob"), Act::Chat));
        match decide("CHAT\n对，一样；这次只解释，不改。", true, "bob") {
            Act::Reply(s) => {
                assert!(s.contains("一样"), "{s}");
                assert!(!s.contains("不改"), "{s}");
                assert!(!s.contains("只解释"), "{s}");
            }
            Act::Edit { .. } | Act::Chat => panic!("expected reply"),
        }
    }

    #[test]
    fn second_line_is_follow_alter_or_halt() {
        assert_eq!(steer_local("停"), Some(Steer::Halt));
        assert_eq!(steer_local("别做了"), Some(Steer::Halt));
        assert_eq!(steer_local("改成块状"), Some(Steer::Alter));
        assert_eq!(steer_local("继续"), Some(Steer::Follow));
        assert_eq!(steer_local("改一下别的"), None);
        assert_eq!(parse_steer("ALTER\n按这句改"), Steer::Alter);
        assert_eq!(parse_steer("HALT"), Steer::Halt);
        assert_eq!(parse_steer("随便说说"), Steer::Follow);
        let n = halt_notice("永杰", "正在改编辑器中");
        assert!(n.contains("停了"), "{n}");
        assert!(n.contains("正在改编辑器中"), "{n}");
    }

    #[test]
    fn brief_uses_file_when_present() {
        let dir = std::env::temp_dir().join(format!("rumi-intent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(brief_from(None).contains("触发："));
        assert!(brief_from(Some(&dir)).contains("触发："));
        std::fs::write(dir.join("intent.txt"), "只认这一句").unwrap();
        let got = brief_from(Some(&dir));
        assert!(got.contains("只认这一句"), "{got}");
        assert!(!got.contains("触发："), "{got}");
        assert!(got.ends_with('\n'));
        std::fs::write(dir.join("intent.txt"), " \n").unwrap();
        assert!(brief_from(Some(&dir)).contains("触发："));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notice_names_the_asker() {
        let n = done_notice("永杰", "光标已改成块状\n其余没动");
        assert!(n.starts_with("永杰，改完了。"), "{n}");
        assert!(n.contains("光标已改成块状"), "{n}");
        assert!(n.contains("其余没动"), "{n}");
        assert!(!n.contains('…'), "{n}");
        let long = "字".repeat(80);
        let wide = done_notice("永杰", &long);
        assert!(wide.contains(&long), "{wide}");
        assert!(!wide.contains('…'), "{wide}");
    }
}
