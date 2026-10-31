/// 改编辑器前的拆解。文案在 agents/rumi.md。
pub(crate) fn brief(agent: &str) -> Result<String, String> {
    crate::agent::prompt::section_from(agent, "INTENT")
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

/// Only self-contained conversation; unknown input stays on the task path.
pub(crate) fn smalltalk(text: &str, has_tasks: bool) -> bool {
    let text = text
        .trim()
        .trim_end_matches(|c: char| c.is_whitespace() || "。！!？?～~.,，；;：:".contains(c));
    let lower = text.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "hey"
            | "hi"
            | "hello"
            | "你好"
            | "嗨"
            | "哈喽"
            | "在吗"
            | "早"
            | "早上好"
            | "下午好"
            | "晚上好"
            | "晚安"
            | "你是谁"
            | "你是谁啊"
            | "你是谁呀"
            | "请问你是谁"
            | "你叫什么"
            | "你叫什么名字"
            | "你叫啥"
            | "你叫啥名字"
            | "你的名字是什么"
            | "who are you"
            | "who r u"
            | "what is your name"
            | "what's your name"
    ) {
        return true;
    }
    !has_tasks
        && (matches!(
            lower.as_str(),
            "谢谢"
                | "多谢"
                | "谢谢你"
                | "thanks"
                | "thank you"
                | "再见"
                | "拜拜"
                | "你好吗"
                | "今天心情不好"
                | "陪我聊聊"
                | "讲个笑话"
                | "讲一个笑话"
                | "写一首诗"
                | "写首诗"
        ))
}

/// 名字说清才返回。没名字、在说功能本身，都不是。
pub fn spawn_name(text: &str) -> Option<String> {
    let t = text.trim();
    if agent_ask(t) != Some(Intent::Spawn) {
        return None;
    }
    called_name(t).or_else(|| agent_ident(t))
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
    [
        "创建",
        "建一个",
        "建个",
        "新建",
        "挂一个",
        "挂个",
        "加一个",
        "加个",
    ]
    .iter()
    .any(|s| t.contains(s))
}

fn feature_talk(t: &str) -> bool {
    [
        "命令",
        "持久",
        "意图",
        "编辑器",
        "改进",
        "问题",
        "不能",
        "支持",
        "判断",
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
    t.chars().all(|c| c.is_ascii_digit())
        || smalltalk(t, true)
        || ["继续", "接着", "然后呢", "走到哪", "进度", "好了没"]
            .iter()
            .any(|s| t.contains(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smalltalk_never_uses_message_length_as_task_intent() {
        for text in [
            "Hey!",
            "你好？",
            "早上好",
            "在吗",
            "你是谁？",
            "你叫什么名字。",
            "who are you?",
            "WHO R U!",
            "What's your name?",
        ] {
            assert!(smalltalk(text, true), "{text}");
        }
        for text in ["谢谢", "讲个笑话", "写一首诗", "今天心情不好"] {
            assert!(smalltalk(text, false), "{text}");
            assert!(!smalltalk(text, true), "{text}");
        }
        for text in [
            "继续",
            "1",
            "好了没",
            "好",
            "好了",
            "查一下",
            "hey，继续删",
            "写首诗保存到文件",
            "你是谁，帮我修这个 bug",
            "who are you and fix the login bug",
        ] {
            assert!(!smalltalk(text, false), "{text}");
            assert!(!smalltalk(text, true), "{text}");
        }
        for text in ["继续", "1", "好了没", "你好"] {
            assert_eq!(steer_local(text), Some(Steer::Follow), "{text}");
        }
    }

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
    fn brief_uses_the_agent_description() {
        assert!(brief(crate::agent::prompt::DEFAULT_AGENT)
            .unwrap()
            .contains("触发："));
        assert_eq!(brief("## INTENT\n只认这一句\n").unwrap(), "只认这一句\n");
        assert!(brief("").is_err());
    }
}
