use std::path::Path;

use crate::agent::llm::Opts;
use crate::agent::model_gateway::ChatConfig;
use crate::presentation::REPLY_STYLE;

pub(crate) const PREAMBLE_LINE: &str = "你是 rumi。";
/// Agent 常驻开场的硬上限（UTF-8 字节）。任务协议、工具 schema 与检索资料不在这里。
pub(crate) const OPENING_MAX_BYTES: usize = 1024;

/// 核心只放模型必须判断的行为底线；笔记、工具/MCP 分发、链接格式、权限与协议由对应层执行。
const SESSION_RULES: &str = "- 先接当前对象；问询/讨论/选方向非授权，明确要办才做。\n\
- 先答已知，只查真缺口；要问说缺什么；能默认办完说默认；仅不可逆/范围不清才停。\n\
- 不改仓库代码/文件；写清改什么/交付/验收后交办；交互改动实机验收；归属不清先问。\n\
- 未验证不称完成；没拿到如实说给下一步；未复现不定论。\n\
- 查现状用工具/MCP只补缺口，不够才shell；只读并发不重读。\n\
- 要办就做或用 rumi_task 交办，别只写规则/笔记/计划；长活写清目标/交付/验收，不在会话连查几十步。\n\
- 回话只讲看得见的；要决定只说选项/后果/卡点，不提机制名/编号。\n\
- 同事实复查两次无进展就停，报卡在哪/缺什么/下一步。";

/// 任务线只补执行侧边界；详细交付契约由 task_acceptance_assemble 按任务形状追加。
const TASK_RULES: &str = "按当前任务和仓库指引执行；先读仓库根 AGENTS.md，读不到就在回执说明。优先用工具，缺权限或工具就如实说；失败、阻塞和未验证项不要写成完成。";

pub(crate) const PROCESS_EVIDENCE: &str =
    "问进程是否在运行只看实时进程；账本或席位不算证据。";
/// 回复风格只保留需要模型判断的骨架；内部词/裸编号扫描与展示由 presentation 负责。
pub(crate) const SELF_CHECK_RULE: &str = "先自查已有依据，确实查不到再问，并说明查过什么、缺什么。";

const ROOM_MENTION: &str = "判断房间里点名执行器的当前消息。只返回一个 JSON 对象：\n\
- 能由 read_tools 直接完成当前请求：{\"kind\":\"read\",\"tool\":\"清单中的工具名\",\"arguments\":{}}；参数只从消息和上下文取。\n\
- 普通对话、解释、讨论：{\"kind\":\"reply\",\"text\":\"正文\"}；动手有实质歧义时只问那一点。\n\
- 明确交办需要操作、后台跟踪或独立交付的工作：{\"kind\":\"task\"}；可附有依据的 goal 与必要 context，不添要求。能直接做完或只读取证不建卡。点名编码执行器且交办具体工程问题时，能定仓库和范围就建卡，否则只澄清缺项。\n\
previous_exchange 只消解当前指代；别人历史不是当前授权。";

pub(crate) fn room_mention_prompt() -> String {
    format!(
        "{ROOM_MENTION}\n{PROCESS_EVIDENCE}\n\n仅当 kind 是 reply 时，text 字段内遵循以下回复口径；外层仍是 JSON：\n{REPLY_STYLE}"
    )
}

pub(crate) fn duty_body_in(data: Option<&Path>, opts: &Opts) -> String {
    let _ = data; // 盘上 duty 不再盖住内嵌口径；改人格改仓库 duty.md 后重编。
    let duty = opts.duty.trim();
    if !duty.is_empty() {
        return duty.to_string();
    }
    if executor_scope(&opts.runner) != rumi_core::protocol::RUMI {
        return String::new();
    }
    super::duty::EMBEDDED_RUMI_DUTY.trim().to_string()
}

pub(crate) fn executor_scope(runner: &str) -> String {
    let executor = crate::prompts::duty::executor_name(false, "", runner);
    if executor.is_empty() || executor == "rumi-tui" || rumi_core::protocol::is_rumi(&executor) {
        rumi_core::protocol::RUMI.into()
    } else {
        executor
    }
}

/// 按统一的分隔规则拼块：空块跳过，块间一个空行。
pub(crate) fn sections(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
pub(crate) fn compose_prompt(
    notes: &Path,
    config: &ChatConfig,
    duty: &str,
    rules_scope: &str,
    executor: &str,
) -> String {
    sections([
        PREAMBLE_LINE.to_string(),
        duty.to_string(),
        rule_notes_block(notes, config, rules_scope, executor),
    ])
}

/// 笔记检索件的渲染辅助，不再自动拼入 agent 常驻开场；agent 需要时用 rumi_note 读原文。
#[cfg(test)]
pub(crate) fn rule_notes_block(
    notes: &Path,
    config: &ChatConfig,
    rules_scope: &str,
    executor: &str,
) -> String {
    let render = rule_notes_render_opts(config, rules_scope, executor);
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    crate::agent::rule_notes::preamble_block_with(notes, cap, &render)
}

#[cfg(test)]
fn rule_notes_render_opts(
    config: &ChatConfig,
    rules_scope: &str,
    executor: &str,
) -> crate::agent::rule_notes::RenderOpts {
    let mut render = config.rule_notes_opts();
    let scope = rules_scope.trim();
    if !scope.is_empty() {
        render.scope = scope.to_string();
    } else if render.scope.is_empty() {
        render.scope = executor.to_string();
    }
    render
}

fn clip_to_opening(mut text: String) -> String {
    if text.len() <= OPENING_MAX_BYTES {
        return text;
    }
    let original = text.len();
    let mut cut = OPENING_MAX_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    let trimmed = text.trim_end().to_string();
    crate::log_err_here(&format!(
        "常驻开场超限：{} 字节 > 上限 {} 字节，已截到 {} 字节",
        original,
        OPENING_MAX_BYTES,
        trimmed.len()
    ));
    trimmed
}

/// Agent 常驻开场。只放紧凑、跨任务稳定的行为底线；不注入规则笔记、目录、链接格式或协议。
pub(crate) fn system_prompt(_config: &ChatConfig, opts: &Opts) -> String {
    let duty = duty_body_in(crate::data_dir(), opts);
    let mut parts = vec![PREAMBLE_LINE.to_string()];
    if !duty.trim().is_empty() {
        parts.push(duty);
    }
    if opts.kind == "task" {
        parts.push(TASK_RULES.to_string());
        if opts.allow_tools {
            parts.push(crate::prompts::texts::texts().task_tool_guide);
        }
    } else {
        parts.push(SESSION_RULES.to_string());
        parts.push(format!("- {PROCESS_EVIDENCE}"));
        parts.push(format!("- {REPLY_STYLE}"));
    }
    clip_to_opening(sections(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin_notes_body() -> &'static str {
        "不应进入开场的笔记正文。"
    }

    #[test]
    fn opening_stays_under_one_kib_for_every_lane_runner_and_tool_mode() {
        assert_eq!(OPENING_MAX_BYTES, 1024);
        let mut opts = Opts::for_test();
        for kind in ["chat", "foreground", "task"] {
            for runner in ["rumi", "mac", "reviewer"] {
                for allow_tools in [true, false] {
                    opts.kind = kind.into();
                    opts.runner = runner.into();
                    opts.allow_tools = allow_tools;
                    opts.duty.clear();
                    let prompt = system_prompt(&ChatConfig::default(), &opts);
                    assert!(
                        prompt.len() <= OPENING_MAX_BYTES,
                        "{kind}/{runner}/{allow_tools} 超预算：{} > {OPENING_MAX_BYTES}\n{prompt}",
                        prompt.len()
                    );
                    assert!(prompt.starts_with(PREAMBLE_LINE), "{prompt}");
                    assert!(!prompt.contains(builtin_notes_body()), "笔记正文不应进常驻开场：{prompt}");
                }
            }
        }
    }

    #[test]
    fn session_opening_carries_only_compact_judgment_rules() {
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.runner = "rumi".into();
        opts.allow_tools = true;
        opts.duty.clear();
        let prompt = system_prompt(&ChatConfig::default(), &opts);
        for part in [
            "你是 rumi。",
            "个人助理",
            "先接当前对象",
            "问询/讨论/选方向非授权",
            "明确要办才做",
            "先答已知",
            "只查真缺口",
            "要问说缺什么",
            "能默认办完说默认",
            "仅不可逆/范围不清才停",
            "不改仓库代码/文件",
            "写清改什么/交付/验收后交办",
            "交互改动实机验收",
            "归属不清先问",
            "未验证不称完成",
            "没拿到如实说给下一步",
            "未复现不定论",
            "只看实时进程",
            "查现状用工具/MCP只补缺口",
            "不够才shell",
            "只读并发不重读",
            "要办就做或用 rumi_task 交办",
            "别只写规则/笔记/计划",
            "长活写清目标/交付/验收",
            "不在会话连查几十步",
            "回话只讲看得见的",
            "要决定只说选项/后果/卡点",
            "不提机制名/编号",
            "同事实复查两次无进展就停",
            "报卡在哪/缺什么/下一步",
            REPLY_STYLE,
        ] {
            assert!(prompt.contains(part), "缺 {part}：\n{prompt}");
        }
        for removed in ["TOOL_ROUTING", "SESSION_EXIT", "任务卡、轮次", "rumi-task:", "AGENTS.md"] {
            assert!(!prompt.contains(removed), "旧或低层细节回到常驻开场：{removed}\n{prompt}");
        }
    }

    #[test]
    fn task_lane_uses_compact_execution_rules_and_tool_guide() {
        let mut opts = Opts::for_test();
        opts.kind = "task".into();
        opts.runner = "mac".into();
        opts.allow_tools = true;
        opts.duty.clear();
        let guide = crate::prompts::texts::texts().task_tool_guide;
        let prompt = system_prompt(&ChatConfig::default(), &opts);
        assert!(prompt.contains(TASK_RULES) && prompt.contains("AGENTS.md"), "{prompt}");
        assert!(prompt.contains(&guide), "task lane 缺工具指引：{prompt}");
        assert!(!prompt.contains("不改仓库代码/文件"), "执行侧不应收到会阻止其改代码的会话规则：{prompt}");
        assert!(prompt.len() <= OPENING_MAX_BYTES);
        opts.allow_tools = false;
        opts.duty.clear();
        assert!(!system_prompt(&ChatConfig::default(), &opts).contains(&guide));
    }

    #[test]
    fn embedded_rumi_duty_is_short_user_assistant() {
        let duty = crate::prompts::duty::EMBEDDED_RUMI_DUTY;
        assert!(duty.contains("个人助理") && duty.contains("把事办成") && duty.contains("教过的口径"), "{duty}");
        assert!(duty.len() < 160, "{duty}");
        assert!(!duty.contains("查资料") && !duty.contains("不是对用户的话题"));
    }

    #[test]
    fn rule_notes_are_on_demand_and_not_part_of_the_opening() {
        let dir = std::env::temp_dir().join(format!("rumi-opening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Rule-Rumi-大规则.md"), format!("---\npriority: 99\nscope: rumi\nsummary: 大规则\n---\n{}\n", "不应进入开场的笔记正文。".repeat(40))).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.runner = "rumi".into();
        opts.allow_tools = true;
        opts.duty.clear();
        let prompt = system_prompt(&ChatConfig::default(), &opts);
        assert!(!prompt.contains("规则笔记") && !prompt.contains("不应进入开场的笔记正文"), "{prompt}");
        assert!(!prompt.contains("Rule-Rumi-大规则"), "{prompt}");
        // 原文仍能按需读取；注入只是从常驻开场退成按需资料。
        let block = rule_notes_block(&dir, &ChatConfig::default(), "rumi", "rumi");
        assert!(block.contains("大规则"), "{block}");
        assert!(block.contains("不应进入开场的笔记正文"), "{block}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_long_duty_is_hard_capped_at_one_kib() {
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.runner = "rumi".into();
        opts.duty = "很长的职责说明。".repeat(300);
        let prompt = system_prompt(&ChatConfig::default(), &opts);
        assert!(prompt.len() <= OPENING_MAX_BYTES, "{}", prompt.len());
        assert!(std::str::from_utf8(prompt.as_bytes()).is_ok());
    }

    #[test]
    fn room_mention_prompt_keeps_protocol_and_reply_style() {
        let prompt = room_mention_prompt();
        for part in [
            "\"kind\":\"read\"",
            "\"kind\":\"reply\"",
            "\"kind\":\"task\"",
            "仅当 kind 是 reply 时",
            REPLY_STYLE,
            PROCESS_EVIDENCE,
        ] {
            assert!(prompt.contains(part), "room mention 缺 {part}：{prompt}");
        }
        assert!(prompt.len() <= OPENING_MAX_BYTES, "room mention 超 1KiB：{}", prompt.len());
    }
}
