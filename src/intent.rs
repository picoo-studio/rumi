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
    /// 对话里要现在挂一个 agent，名字已经说清。
    Spawn,
    /// 要挂 agent，但没给名字。
    NeedName,
}

pub enum Act {
    Reply(String),
    Edit {
        ack: String,
    },
    /// 不改。不要向用户解释这个判断。
    Chat,
    /// 挂上这个名字。不是改代码。
    Spawn { name: String, ack: String },
}

pub fn parse(text: &str) -> Intent {
    let t = text.trim();
    if t.is_empty() || refuses(t) {
        return Intent::Chat;
    }
    if let Some(kind) = agent_ask(t) {
        return kind;
    }
    if edit_verb(t) || t.contains("自我完善") || t.contains("自己改") || states_want(t) {
        return Intent::Edit;
    }
    if defect(t) || maybe(t) {
        return Intent::Unclear;
    }
    Intent::Chat
}

/// 名字说清才返回。没名字、在说功能本身，都不是。
pub fn spawn_name(text: &str) -> Option<String> {
    let t = text.trim();
    if agent_ask(t) != Some(Intent::Spawn) {
        return None;
    }
    called_name(t).or_else(|| agent_ident(t))
}

pub fn needs_confirm(intent: Intent) -> bool {
    matches!(intent, Intent::Edit | Intent::Unclear)
}

/// Model text is untrusted. No parseable EDIT, or a reply that backs off, never edits.
/// 不改时不向用户解释这个判断。
pub fn decide(raw: &str, may_edit: bool, asker: &str) -> Act {
    let Some(verdict) = parse_verdict(raw) else {
        return Act::Chat;
    };
    match verdict {
        Verdict::Agent { name, reply } => {
            if reply_refuses(&reply) {
                return chat_or_reply(asker, &reply);
            }
            let ack = if reply.is_empty() {
                spawn_body(&name)
            } else {
                reply
            };
            Act::Spawn {
                name,
                ack: address(asker, &ack),
            }
        }
        Verdict::Chat(reply) => chat_or_reply(asker, &reply),
        Verdict::Edit(reply) => {
            if reply_refuses(&reply) {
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
    }
}

pub fn spawn_notice(asker: &str, name: &str) -> String {
    address(asker, &spawn_body(name))
}

pub fn need_name_notice(asker: &str) -> String {
    address(asker, "要挂 agent，说名字。")
}

fn spawn_body(name: &str) -> String {
    format!("挂上了 {name}。断线还在。")
}

pub fn done_notice(asker: &str, summary: &str) -> String {
    let body = summary.trim();
    if body.is_empty() {
        return address(asker, "这轮没有返回说明，无法确认是否完成。");
    }
    address(asker, body)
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

enum Verdict {
    Edit(String),
    Chat(String),
    Agent { name: String, reply: String },
}

fn parse_verdict(raw: &str) -> Option<Verdict> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let mut parts = first.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let inline = parts.next().unwrap_or("").trim();
    let kind = norm(head);
    if kind == "agent" {
        let name = inline.split_whitespace().next().unwrap_or("");
        let name = name.trim_matches(|c: char| "。，,".contains(c));
        let mut reply = inline
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        for line in lines {
            if !reply.is_empty() {
                reply.push('\n');
            }
            reply.push_str(line);
        }
        if !usable_name(name) {
            return Some(Verdict::Chat(reply));
        }
        return Some(Verdict::Agent {
            name: name.to_string(),
            reply,
        });
    }
    let edit = match kind.as_str() {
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
    Some(if edit {
        Verdict::Edit(reply)
    } else {
        Verdict::Chat(reply)
    })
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

fn agent_ask(t: &str) -> Option<Intent> {
    if !wants_new_agent(t) || feature_talk(t) || asking(t) {
        return None;
    }
    if called_name(t).or_else(|| agent_ident(t)).is_some() {
        Some(Intent::Spawn)
    } else {
        Some(Intent::NeedName)
    }
}

fn wants_new_agent(t: &str) -> bool {
    if !t.to_ascii_lowercase().contains("agent") {
        return false;
    }
    ["创建", "建一个", "建个", "新建", "挂一个", "挂个", "加一个", "加个"]
        .iter()
        .any(|s| t.contains(s))
}

fn feature_talk(t: &str) -> bool {
    [
        "命令", "持久", "意图", "编辑器", "改进", "问题", "不能", "支持", "判断",
    ]
    .iter()
    .any(|s| t.contains(s))
}

fn asking(t: &str) -> bool {
    t.contains('？')
        || t.contains('?')
        || t.contains("怎么")
        || t.contains("为什么")
        || t.contains("如何")
        || t.contains("是什么")
}

fn called_name(t: &str) -> Option<String> {
    for mark in ["名字是", "名字叫", "叫"] {
        if let Some(name) = t.split(mark).nth(1).and_then(take_called) {
            return Some(name);
        }
    }
    None
}

fn take_called(s: &str) -> Option<String> {
    let s = s.trim_start_matches(|c: char| c.is_whitespace() || "：:「\"'".contains(c));
    let s = s.strip_prefix("一个").unwrap_or(s).trim_start();
    let raw: String = s
        .chars()
        .take_while(|c| !c.is_whitespace() && !"，。！？、,.!?:：;；的」\"'".contains(*c))
        .collect();
    let raw = raw.trim_matches(|c: char| "「」\"'".contains(c));
    usable_name(raw).then(|| raw.to_string())
}

fn agent_ident(t: &str) -> Option<String> {
    let lower = t.to_ascii_lowercase();
    let idx = lower.find("agent")?;
    let after = t.get(idx + "agent".len()..)?;
    // 逗号隔开也是名字：建个agent，max-bridge
    let after = after.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '：' | ':' | '，' | ',' | '、')
    });
    let raw: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    (raw.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && usable_name(&raw))
        .then_some(raw)
}

fn usable_name(name: &str) -> bool {
    crate::protocol::valid_name(name) && name != "copilot" && !name.eq_ignore_ascii_case("agent")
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

/// 没说改，但落点的样子已经说清。提问不算。
fn states_want(t: &str) -> bool {
    if asking(t) {
        return false;
    }
    [
        "感觉应该",
        "应该要",
        "应该用",
        "来体现",
        "独立起一行",
        "各占一行",
        "单独一行",
        "形成记录",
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
        assert_eq!(
            parse("系统信息，感觉应该要用灰色的字来体现，而且进入、离开的这类信息，可以独立起一行，形成记录"),
            Intent::Edit
        );
        assert_eq!(parse("系统信息是什么"), Intent::Chat);
        assert_eq!(parse("写一首诗"), Intent::Chat);
        assert_eq!(parse("不要改这个"), Intent::Chat);
        assert_eq!(parse(""), Intent::Chat);
        assert_eq!(parse("帮我创建一个叫 coder 的 agent"), Intent::Spawn);
        assert_eq!(
            spawn_name("帮我创建一个叫 coder 的 agent").as_deref(),
            Some("coder")
        );
        assert_eq!(parse("建一个 agent 叫 scribe"), Intent::Spawn);
        assert_eq!(spawn_name("创建 agent foo").as_deref(), Some("foo"));
        assert_eq!(parse("创建一个 agent"), Intent::NeedName);
        assert_eq!(spawn_name("创建一个 agent"), None);
        assert_eq!(
            parse("帮我建个agent，max-bridge，管理max-bridge这个项目的所有事情"),
            Intent::Spawn
        );
        assert_eq!(
            spawn_name("帮我建个agent，max-bridge，管理max-bridge这个项目的所有事情").as_deref(),
            Some("max-bridge")
        );
        assert_eq!(
            parse("我感觉目前的/agent命令，有两个问题，1 不能持久化，没有永久存在 2 要支持我跟你对话期间，可以创建agent，你应该要帮我把意图判断改进一下"),
            Intent::Edit
        );
        assert_eq!(parse("怎么创建 agent"), Intent::Chat);
        let n = spawn_notice("奇犽", "coder");
        assert!(n.contains("挂上了 coder"), "{n}");
        assert!(n.contains("断线还在"), "{n}");
        assert!(need_name_notice("奇犽").contains("说名字"));
    }

    #[test]
    fn decide_edits_only_on_confirmed_grant() {
        match decide("EDIT\n收到，我改光标", true, "奇犽") {
            Act::Edit { ack } => assert!(ack.starts_with("奇犽"), "{ack}"),
            Act::Reply(s) => panic!("{s}"),
            Act::Chat | Act::Spawn { .. } => panic!("not edit"),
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
        match decide("AGENT coder\n挂上了", false, "bob") {
            Act::Spawn { name, ack } => {
                assert_eq!(name, "coder");
                assert!(ack.starts_with("bob"), "{ack}");
            }
            Act::Reply(s) => panic!("{s}"),
            Act::Edit { .. } | Act::Chat => panic!("not spawn"),
        }
        assert!(matches!(
            decide("AGENT\n没名字", true, "bob"),
            Act::Chat | Act::Reply(_)
        ));
        match decide("CHAT\n对，一样；这次只解释，不改。", true, "bob") {
            Act::Reply(s) => {
                assert!(s.contains("一样"), "{s}");
                assert!(!s.contains("不改"), "{s}");
                assert!(!s.contains("只解释"), "{s}");
            }
            Act::Edit { .. } | Act::Chat | Act::Spawn { .. } => panic!("expected reply"),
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
        let n = halt_notice("奇犽", "正在改编辑器中");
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
        let n = done_notice("奇犽", "光标已改成块状\n其余没动");
        assert_eq!(n, "奇犽，光标已改成块状\n其余没动");
        assert!(!n.contains('…'), "{n}");
        let long = "字".repeat(80);
        let wide = done_notice("奇犽", &long);
        assert!(wide.contains(&long), "{wide}");
        assert!(!wide.contains('…'), "{wide}");
    }

    #[test]
    fn notice_preserves_questions_and_incomplete_work() {
        for body in [
            "待办要立即执行吗？还没开工。",
            "已决定沿用现有派发方式，尚未修改。",
            "修改已完成，验证失败。",
        ] {
            assert_eq!(done_notice("奇犽", body), format!("奇犽，{body}"));
        }
        assert_eq!(
            done_notice("奇犽", "  \n"),
            "奇犽，这轮没有返回说明，无法确认是否完成。"
        );
        assert_eq!(done_notice("奇犽", "奇犽，还需确认。"), "奇犽，还需确认。");
        assert_eq!(done_notice("", "  尚未完成。  "), "尚未完成。");
    }
}
