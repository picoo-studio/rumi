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
}

pub fn parse(text: &str) -> Intent {
    let t = text.trim();
    if t.is_empty() || refuses(t) {
        return Intent::Chat;
    }
    if edit_verb(t)
        || fix_flow_feedback(t)
        || t.contains("自我完善")
        || t.contains("自己改")
        || states_want(t)
    {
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
        .trim_end_matches(|c: char| c.is_whitespace() || "。！!？?～~".contains(c));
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

fn asking(t: &str) -> bool {
    t.contains('？')
        || t.contains('?')
        || t.contains("怎么")
        || t.contains("为什么")
        || t.contains("如何")
        || t.contains("是什么")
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

fn fix_flow_feedback(t: &str) -> bool {
    if asking(t) {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let mentions_fix_flow = t.contains("fix流程")
        || t.contains("fix 流程")
        || t.contains("修复流")
        || lower.contains("fix flow");
    let asks_change = [
        "没自动",
        "没有自动",
        "自动进入",
        "触发",
        "识别",
        "改进",
        "优化",
        "你看看",
        "看一下",
    ]
    .iter()
    .any(|cue| t.contains(cue));
    mentions_fix_flow && asks_change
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
        for text in ["Hey!", "你好？", "早上好", "在吗"] {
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
        // 自然语言挂 agent 已移除；只走 /agent。这些句子不再拦截。
        assert_eq!(parse("帮我创建一个叫 coder 的 agent"), Intent::Chat);
        assert_eq!(parse("建一个 agent 叫 scribe"), Intent::Chat);
        assert_eq!(parse("创建一个 agent"), Intent::Chat);
        assert_eq!(
            parse("帮我建个agent，max-bridge，管理max-bridge这个项目的所有事情"),
            Intent::Chat
        );
        assert_eq!(
            parse("我感觉目前的/agent命令，有两个问题，1 不能持久化，没有永久存在 2 要支持我跟你对话期间，可以创建agent，你应该要帮我把意图判断改进一下"),
            Intent::Edit
        );
        assert_eq!(
            parse("这个处理，没有自动进入fix流程，我觉得意图识别需要改进一下 这个你看看"),
            Intent::Edit
        );
        assert_eq!(parse("怎么创建 agent"), Intent::Chat);
    }

    #[test]
    fn ambiguous_control_text_is_not_smalltalk() {
        assert_eq!(steer_local("停"), Some(Steer::Halt));
        assert_eq!(steer_local("别做了"), Some(Steer::Halt));
        assert_eq!(steer_local("改成块状"), Some(Steer::Alter));
        assert_eq!(steer_local("继续"), Some(Steer::Follow));
        assert_eq!(steer_local("改一下别的"), None);
    }

    #[test]
    fn brief_uses_the_agent_description() {
        assert!(brief(crate::agent::prompt::DEFAULT_AGENT)
            .unwrap()
            .contains("先明确落点、改动、验证方式"));
        assert_eq!(brief("## INTENT\n只认这一句\n").unwrap(), "只认这一句\n");
        assert!(brief("").is_err());
    }
}
