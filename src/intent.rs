/// Whether an @rumi line is asking to change the editor, before any tool runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intent {
    Edit,
    Chat,
    Unclear,
}

pub enum Act {
    Reply(String),
    Edit { ack: String },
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
pub fn decide(raw: &str, may_edit: bool, asker: &str) -> Act {
    let Some((edit, reply)) = parse_verdict(raw) else {
        return Act::Reply(address(asker, "这句话我没解析成改编辑器，先不改。"));
    };
    if !edit || reply_refuses(&reply) {
        let reply = if reply.is_empty() {
            "这句不是改编辑器，我只回复。"
        } else {
            reply.as_str()
        };
        return Act::Reply(address(asker, reply));
    }
    if !may_edit {
        return Act::Reply(address(asker, "这是改编辑器行为，你没有修改权限，我不动代码。"));
    }
    let ack = if reply.is_empty() {
        "收到。这是改编辑器行为，我开始改，改完通知你。"
    } else {
        reply.as_str()
    };
    Act::Edit { ack: address(asker, ack) }
}

pub fn done_notice(asker: &str, summary: &str) -> String {
    let line = summary
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("改完了");
    address(asker, &format!("改完了。{}", clip(line, 48)))
}

pub fn fail_notice(asker: &str, err: &str) -> String {
    address(asker, &format!("这轮没改成。{}", clip(err.trim(), 48)))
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
    ["不要改", "别改", "先别动", "不要动代码", "先不要改", "先不改"]
        .iter()
        .any(|s| t.contains(s))
}

fn edit_verb(t: &str) -> bool {
    [
        "修改", "修复", "修正", "调整", "优化", "重构", "完善", "实现", "添加", "加上", "加个",
        "新增", "删除", "去掉", "移除", "换成", "替换", "禁用", "补上", "补一下", "改成", "改下",
        "改一下", "改改", "修一下", "修好", "改掉", "修掉", "改进",
    ]
    .iter()
    .any(|s| t.contains(s))
        || t.contains('改')
        || t.contains('修')
}

fn defect(t: &str) -> bool {
    [
        "bug", "BUG", "报错", "失效", "坏了", "不对", "有问题", "异常", "没反应", "不能用",
        "点不动",
    ]
    .iter()
    .any(|s| t.contains(s))
}

fn maybe(t: &str) -> bool {
    ["处理一下", "弄一下", "看一下代码", "检查一下", "帮我看"].iter().any(|s| t.contains(s))
}

fn reply_refuses(reply: &str) -> bool {
    ["不改", "不会改", "不能改", "先不改", "不动代码", "先不动"]
        .iter()
        .any(|s| reply.contains(s))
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
        }
        assert!(matches!(
            decide("EDIT\n我来改", false, "bob"),
            Act::Reply(s) if s.contains("没有修改权限")
        ));
        assert!(matches!(
            decide("CHAT\n这句只是问问", true, "bob"),
            Act::Reply(_)
        ));
        assert!(matches!(
            decide("EDIT\n先不改", true, "bob"),
            Act::Reply(_)
        ));
        assert!(matches!(
            decide("我随便说说", true, "bob"),
            Act::Reply(s) if s.contains("先不改")
        ));
    }

    #[test]
    fn notice_names_the_asker() {
        let n = done_notice("永杰", "光标已改成块状\n其余没动");
        assert!(n.starts_with("永杰，改完了。"), "{n}");
        assert!(n.contains("光标已改成块状"), "{n}");
    }
}
