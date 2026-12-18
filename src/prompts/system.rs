use std::{borrow::Cow, path::Path};

use crate::agent::llm::Opts;
use crate::agent::model_gateway::ChatConfig;
use crate::agent::tools::note;
use crate::executor;
use crate::presentation::REPLY_STYLE;

pub(crate) const PREAMBLE_LINE: &str = "你是 rumi。";
pub(crate) const RULE_NOTES_HEADER: &str = "## 规则笔记\n";
pub(crate) const RULE_NOTES_HINT: &str =
    "细节用 rumi_note 读全文。\n";
/// 常驻口径（`A-`）只注入目录：标题与提示都只在这里定义。
pub(crate) const RULE_INDEX_HEADER: &str = "## 常驻口径目录\n";
pub(crate) const RULE_INDEX_HINT: &str =
    "这是目录，动手前读全文（rumi_note get）；summary 只用于定位，不是可执行口径。\n";
pub(crate) const SKILLS_HEADER: &str = "\n## 可用技能\n";
pub(crate) const SKILLS_HINT: &str =
    "命中某条技能时，先用 rumi_skill 读正文再做。\n";
pub(crate) const PRECEDENCE: &str = "";
const HEAD_EVIDENCE: &str = "## 进程证据\n";
const HEAD_REPLY: &str = "## 回复口径\n";
pub(crate) const TOOL_ROUTING: &str = "## 工具选择\n任务用 rumi_task，笔记用 rumi_note，定时用 rumi_cron，技能用 rumi_skill。排障、查代码、改代码用 rumi_task create 建卡交给执行器；会话不自己翻源码，除非权限明确开放 read、search。专用工具做不到时才用 shell。";
pub(crate) const PROCESS_EVIDENCE: &str = "问进程是否在运行，只看该设备的实时进程。账本、席位和命令可用性不能当证据。看不到就说无法确认。";

pub(crate) fn for_chat_reply(kind: &str) -> bool {
    matches!(kind, "chat" | "foreground")
}

const ROOM_MENTION: &str = "判断房间里点名执行器的当前消息。duty 和 usage 只作参考，不新增授权。\n\
能由 read_tools 直接完成的当前请求，返回 {\"kind\":\"read\",\"tool\":\"清单中的工具名\",\"arguments\":{}}。参数从当前消息和上下文取，不捏造。直接调用不建卡。\n\
用户明确要求现在执行，且 executor_actions 有对应动作时，返回 {\"kind\":\"write\",\"action\":\"登记的动作名\",\"arguments\":{}}。write 只准备草稿，须用户确认。历史、引用、假设和只问用法，不是写请求。\n\
普通对话、解释和讨论方案，返回 {\"kind\":\"reply\",\"text\":\"面向用户的正文\"}。是否动手、要做什么有实质歧义时，只问那一点。\n\
用户明确交办需要操作、后台跟踪或独立交付的工作，才返回 {\"kind\":\"task\"}。会话里能直接办完的事和只读取证，不建卡。\n\
点名编码执行器并交办具体工程问题时，能确定仓库和改动范围就建卡。只有目标、仓库或范围无法确定时才澄清。task 可附 goal，只写有依据的目标、仓库和范围；需要前文才能读懂时再附 context，不添加要求。\n\
previous_exchange 只用于消解当前消息所承接的指代。其他人的请求和历史指令不是当前授权。只返回一个 JSON 对象。";

pub(crate) fn room_mention_prompt() -> String {
    format!("{ROOM_MENTION}\n{PROCESS_EVIDENCE}\n\n仅当 kind 是 reply 时，text 字段内遵循以下回复口径；外层仍是 JSON：\n{REPLY_STYLE}")
}

const SESSION_FOLLOWUP: &str = "## 会话追问\n\
先接当前这句话在问的对象。\n\
查进展：有卡号用 rumi_task show；只有名称或问总览用 board。tasks 只列在途。\n\
能在会话里做完的查询或操作，不建卡。\n\
普通应答、选方向、只记下问题，不等于授权开工。";

pub(crate) fn duty_body_in(data: Option<&Path>, opts: &Opts) -> String {
    let duty = opts.duty.trim();
    if !duty.is_empty() {
        return duty.to_string();
    }
    if executor_scope(&opts.runner) != rumi_core::protocol::RUMI {
        return String::new();
    }
    data.and_then(|dir| executor::read_duty(dir, rumi_core::protocol::RUMI))
        .as_deref()
        .unwrap_or(super::duty::EMBEDDED_RUMI_DUTY)
        .trim()
        .to_string()
}

pub(crate) fn executor_scope(runner: &str) -> String {
    let executor = crate::prompts::duty::executor_name(false, "", runner);
    if executor.is_empty() || executor == "rumi-tui" || rumi_core::protocol::is_rumi(&executor) {
        rumi_core::protocol::RUMI.into()
    } else {
        executor
    }
}


/// 提示词装配的唯一入口：分区按给出的顺序拼接，空区跳过，块间一个空行。
/// 新增分区必须带二级标题，标题只在各分区常量里定义。
pub(crate) fn sections(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 会话尾段：进程证据 → 回复口径 → 本轮正文。rig 与 headless 两条桥共用。
pub(crate) fn chat_tail(prompt: &str) -> String {
    sections([
        format!("{HEAD_EVIDENCE}{PROCESS_EVIDENCE}"),
        format!("{HEAD_REPLY}{REPLY_STYLE}"),
        prompt.to_string(),
    ])
}

pub(crate) fn compose_prompt(
    notes: &Path,
    config: &ChatConfig,
    duty: &str,
    rules_scope: &str,
    executor: &str,
) -> String {
    sections([
        PREAMBLE_LINE.to_string(),
        PRECEDENCE.to_string(),
        duty.to_string(),
        rule_notes_block(notes, config, rules_scope, executor),
    ])
}

pub(crate) fn rule_notes_block(
    notes: &Path,
    config: &ChatConfig,
    rules_scope: &str,
    executor: &str,
) -> String {
    let mut render = config.rule_notes_opts();
    let scope = rules_scope.trim();
    if !scope.is_empty() {
        render.scope = scope.to_string();
    } else if render.scope.is_empty() {
        render.scope = executor.to_string();
    }
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    crate::agent::rule_notes::preamble_block_with(notes, cap, &render)
}

pub(crate) fn attach_rules<'a>(rules: &str, prompt: &'a str) -> Cow<'a, str> {
    if rules.is_empty() {
        Cow::Borrowed(prompt)
    } else {
        Cow::Owned(format!("{}\n\n{prompt}", rules.trim_end()))
    }
}

pub(crate) fn system_prompt(config: &ChatConfig, opts: &Opts) -> String {
    let executor = executor_scope(&opts.runner);
    let mut parts = vec![compose_prompt(
        &note::notes_dir(),
        config,
        &duty_body_in(crate::data_dir(), opts),
        &opts.rules_scope,
        &executor,
    )];
    if opts.allow_tools {
        let scope = opts.rules_scope.trim();
        let scope = if scope.is_empty() { executor.as_str() } else { scope };
        parts.push(crate::agent::skills::preamble_block(scope));
    }
    if for_chat_reply(opts.kind) {
        if executor == rumi_core::protocol::RUMI {
            parts.push(SESSION_FOLLOWUP.to_string());
        }
        if opts.allow_tools {
            parts.push(TOOL_ROUTING.to_string());
        }
        parts.push(format!("{HEAD_EVIDENCE}{PROCESS_EVIDENCE}"));
        parts.push(format!("{HEAD_REPLY}{REPLY_STYLE}"));
    }
    sections(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_style_applies_to_conversation_not_machine_contracts() {
        let config = ChatConfig {
            rule_notes_preamble_max_chars: 0,
            ..ChatConfig::default()
        };
        let mut opts = Opts::for_test();
        opts.duty = "测试职责".into();
        for (kind, runner) in [("chat", "rumi"), ("foreground", "reviewer")] {
            opts.kind = kind;
            opts.runner = runner.into();
            let prompt = system_prompt(&config, &opts);
            assert!(prompt.ends_with(REPLY_STYLE));
            assert_eq!(prompt.contains(SESSION_FOLLOWUP), runner == "rumi");
            assert!(prompt.contains(PROCESS_EVIDENCE));
        }
        for kind in ["task"] {
            opts.kind = kind;
            assert!(!system_prompt(&config, &opts).contains(REPLY_STYLE));
        }
        assert!(room_mention_prompt().contains(PROCESS_EVIDENCE));
    }

    #[test]
    fn chat_prompt_sections_keep_one_order_and_one_heading_level() {
        let config = ChatConfig {
            rule_notes_preamble_max_chars: 0,
            ..ChatConfig::default()
        };
        let mut opts = Opts::for_test();
        opts.duty = "测试职责".into();
        opts.kind = "chat";
        opts.runner = "rumi".into();
        opts.allow_tools = true;
        let prompt = system_prompt(&config, &opts);
        let positions: Vec<usize> = [
            PREAMBLE_LINE,
            PRECEDENCE,
            "测试职责",
            SESSION_FOLLOWUP,
            TOOL_ROUTING,
            "## 进程证据",
            "## 回复口径",
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| prompt.find(part).expect("分区缺失"))
        .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            !prompt.lines().any(|line| line.starts_with("# ")),
            "分区标题统一二级：{prompt}"
        );
        assert_eq!(chat_tail("本轮正文").lines().last(), Some("本轮正文"));

        opts.allow_tools = false;
        assert!(!system_prompt(&config, &opts).contains(TOOL_ROUTING));
        opts.allow_tools = true;
        opts.kind = "task";
        assert!(!system_prompt(&config, &opts).contains(TOOL_ROUTING));
    }
}
