use std::{borrow::Cow, path::Path};

use crate::agent::llm::Opts;
use crate::agent::model_gateway::ChatConfig;
use crate::agent::tools::note;
use crate::presentation::REPLY_STYLE;

pub(crate) const PREAMBLE_LINE: &str = "你是 rumi。";
/// 开场静态注入总硬上限：规则正文 > 常驻目录 > 技能清单，超限按此优先级反向截断。
pub(crate) const OPENING_MAX_BYTES: usize = 8 * 1024;
pub(crate) const RULE_NOTES_HEADER: &str = "## 规则笔记\n";
pub(crate) const RULE_NOTES_HINT: &str =
    "细节用 rumi_note 读全文。\n";
/// 常驻口径（`A-`）只注入目录：标题与提示都只在这里定义。
pub(crate) const RULE_INDEX_HEADER: &str = "## 常驻口径目录\n";
pub(crate) const RULE_INDEX_HINT: &str = "索引不是口径，动手前用 rumi_note get 读全文。\n";
/// 笔记前缀与 PARA 归类判据：固定进开场，不因规则库/目录为空而消失；
/// 与 `A-Rumi-笔记命名`、`rumi_note` 工具说明同口径。
pub(crate) const NOTE_PARA_BLOCK: &str = "## 笔记前缀与 PARA 归类\n\
- 五前缀：`Rule-`＝Rules 硬规矩全文注入；`R-`＝Resources 参考资料，不注入；`P-`＝Projects；`A-`＝Areas 长期口径注入 summary 作索引（索引不是口径，动手前读全文）；`Archive-`＝Archives 归档，不注入、不进索引。\n\
- 新建或改名前先 rumi_note list 对齐既有族；按「我现在和它的关系」不按学科主题。\n\
- 命名 `<前缀>-<域>-<主题>`；同族合并，不无限增篇；新增域先问用户。";
pub(crate) const SKILLS_HEADER: &str = "\n## 可用技能\n";
pub(crate) const SKILLS_HINT: &str = "命中技能先用 rumi_skill 读正文。\n";
pub(crate) const PRECEDENCE: &str = "";
const HEAD_EVIDENCE: &str = "## 进程证据\n";
const HEAD_REPLY: &str = "## 回复口径\n";
pub(crate) const TOOL_ROUTING: &str = "## 工具选择\n改代码与排障验证建卡交给执行器；无 read/search 权限时不借 shell 翻源码，专用工具做不到时才用 shell。";
/// 会话线的中途出口：会话进行中才发现要动手，当轮就交出去，不等轮次／时间上限。
/// 首轮的去向由 `agent::session_route` 先定；这一句管进对话循环之后半路才发现的事。
pub(crate) const SESSION_EXIT: &str = "## 会话中途出口\n会话进行中才发现要改代码、要写文件或一轮做不完，当轮就用 rumi_task 建卡交出去（已有在办卡就续办到那张），不自己动手，不等最后。";
/// 接卡执行侧（task lane）的工具指引：五个内置工具与按需 MCP 先用，shell 兜底。
/// 只进 task lane 开场；在开场 8KiB 预算内腾位后注入（见 NOTE_PARA_BLOCK、rule_notes 兜底摘要）。
/// 文案可调，内建缺省在 `prompts::texts::DEFAULT_TASK_TOOL_GUIDE`。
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

const SESSION_FOLLOWUP: &str = "## 会话追问\n先接当前这句话在问的对象；普通应答、选方向、只记下问题不等于授权开工。";

pub(crate) const SELF_CHECK_RULE: &str = "## 待决先自查\n缺关键事实且会改变结论时先自查（笔记、账本、既有文档或实现）；确实查不到才问，并写清查过哪些、缺哪项。";
pub(crate) const DECISION_DEFAULT_RULE: &str = "## 默认即执行\n能给出默认口径就按该默认做完，并在回复里写明用了哪个默认。只有不可逆、范围不清、或缺的事实只有用户知道时，才停下来问。";

pub(crate) fn duty_body_in(data: Option<&Path>, opts: &Opts) -> String {
    let _ = data; // 盘上 duty 不再盖住内嵌口径；改人格改仓库 duty.md 后重编。
    let duty = opts.duty.trim();
    if !duty.is_empty() {
        return duty.to_string();
    }
    if executor_scope(&opts.runner) != rumi_core::protocol::RUMI {
        return String::new();
    }
    // rumi 开场只认内嵌职责（随仓库产品口径），避免 ~/.rumi 过时短稿盖住当前口径。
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
    let render = rule_notes_render_opts(config, rules_scope, executor);
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    let text = crate::agent::rule_notes::preamble_block_with(notes, cap, &render);
    let block = join_note_para(&text);
    if block.len() <= OPENING_MAX_BYTES {
        return block;
    }
    let truncated = rule_notes_block_within(notes, config, rules_scope, executor, OPENING_MAX_BYTES);
    crate::log_err_here(&format!(
        "开场注入超限：规则笔记 {} 字节 > 上限 {OPENING_MAX_BYTES} 字节，截断后 {} 字节",
        block.len(),
        truncated.len()
    ));
    truncated
}

/// 先扣固定 PARA 判据的字节，剩下的全给规则正文与常驻目录。
pub(crate) fn rule_notes_block_within(
    notes: &Path,
    config: &ChatConfig,
    rules_scope: &str,
    executor: &str,
    max_bytes: usize,
) -> String {
    let render = rule_notes_render_opts(config, rules_scope, executor);
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    let budget = max_bytes.saturating_sub(note_para_len());
    let text = crate::agent::rule_notes::preamble_block_within(notes, cap, budget, &render);
    join_note_para(&text)
}

fn note_para_len() -> usize {
    NOTE_PARA_BLOCK.len() + 2
}

/// 固定 PARA 判据在前，规则正文与常驻目录在后；两边相接处一个空行。
fn join_note_para(text: &str) -> String {
    let note = text.trim();
    if note.is_empty() {
        NOTE_PARA_BLOCK.to_string()
    } else {
        format!("{NOTE_PARA_BLOCK}\n\n{note}")
    }
}

pub(crate) fn attach_rules<'a>(rules: &str, prompt: &'a str) -> Cow<'a, str> {
    if rules.is_empty() {
        Cow::Borrowed(prompt)
    } else {
        Cow::Owned(format!("{}\n\n{prompt}", rules.trim_end()))
    }
}

fn rule_notes_render_opts(config: &ChatConfig, rules_scope: &str, executor: &str) -> crate::agent::rule_notes::RenderOpts {
    let mut render = config.rule_notes_opts();
    let scope = rules_scope.trim();
    if !scope.is_empty() {
        render.scope = scope.to_string();
    } else if render.scope.is_empty() {
        render.scope = executor.to_string();
    }
    render
}

fn assemble_opening(head: &str, rules: &str, skills: &str, tail: &str) -> String {
    sections([
        head.to_string(),
        rules.to_string(),
        skills.to_string(),
        tail.to_string(),
    ])
}

pub(crate) fn system_prompt(config: &ChatConfig, opts: &Opts) -> String {
    let executor = executor_scope(&opts.runner);
    let notes = note::notes_dir();
    let head = sections([
        PREAMBLE_LINE.to_string(),
        PRECEDENCE.to_string(),
        duty_body_in(crate::data_dir(), opts),
    ]);
    let scope = opts.rules_scope.trim();
    let scope = if scope.is_empty() { executor.as_str() } else { scope };
    let mut rules = crate::prompts::system::rule_notes_block(&notes, config, &opts.rules_scope, &executor);
    let mut skills = if opts.allow_tools {
        crate::agent::skills::preamble_block(scope)
    } else {
        String::new()
    };
    let mut tail = Vec::new();
    if for_chat_reply(opts.kind) {
        if executor == rumi_core::protocol::RUMI {
            tail.push(SESSION_FOLLOWUP.to_string());
        }
        tail.push(SELF_CHECK_RULE.to_string());
        tail.push(DECISION_DEFAULT_RULE.to_string());
        if opts.allow_tools {
            tail.push(TOOL_ROUTING.to_string());
            tail.push(SESSION_EXIT.to_string());
        }
        tail.push(format!("{HEAD_EVIDENCE}{PROCESS_EVIDENCE}"));
        tail.push(format!("{HEAD_REPLY}{REPLY_STYLE}"));
    }
    if opts.kind == "task" && opts.allow_tools {
        tail.push(crate::prompts::texts::texts().task_tool_guide);
    }
    let tail = sections(tail);
    let mut prompt = assemble_opening(&head, &rules, &skills, &tail);
    if prompt.len() > OPENING_MAX_BYTES {
        let original_prompt = prompt.len();
        let original_rules = rules.len();
        let original_skills = skills.len();
        let empty = assemble_opening(&head, "", "", &tail);
        // 非空块在 sections 里多占一个空行分隔（2 字节），块自身预算需先扣除。
        let rules_budget = OPENING_MAX_BYTES.saturating_sub(empty.len() + 2);
        rules = crate::prompts::system::rule_notes_block_within(
            &notes, config, &opts.rules_scope, &executor, rules_budget,
        );
        let without_skills = assemble_opening(&head, &rules, "", &tail);
        let skills_budget = OPENING_MAX_BYTES.saturating_sub(without_skills.len() + 2);
        skills = if opts.allow_tools {
            crate::agent::skills::preamble_block_within(scope, skills_budget)
        } else {
            String::new()
        };
        prompt = assemble_opening(&head, &rules, &skills, &tail);
        crate::log_err_here(&format!(
            "开场注入超限：{original_prompt} 字节 > 上限 {OPENING_MAX_BYTES} 字节；规则笔记 {original_rules}→{} 字节，技能清单 {original_skills}→{} 字节，截断后 {} 字节",
            rules.len(),
            skills.len(),
            prompt.len()
        ));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_style_and_sections_follow_kind_order_and_one_heading_level() {
        let config = ChatConfig { rule_notes_preamble_max_chars: 0, ..ChatConfig::default() };
        let mut opts = Opts::for_test();
        opts.duty = "测试职责".into();
        for (kind, runner) in [("chat", "rumi"), ("foreground", "reviewer")] {
            opts.kind = kind;
            opts.runner = runner.into();
            let prompt = system_prompt(&config, &opts);
            assert!(prompt.ends_with(REPLY_STYLE) && prompt.contains(PROCESS_EVIDENCE));
            assert_eq!(prompt.contains(SESSION_FOLLOWUP), runner == "rumi");
            assert!(prompt.contains(SELF_CHECK_RULE) && prompt.contains("查过哪些") && prompt.contains("缺哪项"));
            assert!(prompt.contains(DECISION_DEFAULT_RULE) && prompt.contains("默认即执行"));
            assert!(!prompt.contains("可自查的事不许推回给人"));
        }
        opts.kind = "chat";
        opts.runner = "rumi".into();
        opts.allow_tools = true;
        let prompt = system_prompt(&config, &opts);
        let positions: Vec<usize> = [
            PREAMBLE_LINE, PRECEDENCE, "测试职责", SESSION_FOLLOWUP, SELF_CHECK_RULE, DECISION_DEFAULT_RULE, TOOL_ROUTING, SESSION_EXIT, "## 进程证据", "## 回复口径",
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| prompt.find(part).expect("分区缺失"))
        .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!prompt.lines().any(|line| line.starts_with("# ")), "分区标题统一二级：{prompt}");
        assert!(!prompt.contains("查进展：") && !prompt.contains("任务用 rumi_task"), "重复句应已删除：{prompt}");
        assert!(!prompt.contains("## 会话进展"), "会话进展不再带独立标题：{prompt}");
        assert_eq!(chat_tail("本轮正文").lines().last(), Some("本轮正文"));
        assert!(room_mention_prompt().contains(PROCESS_EVIDENCE));
        assert!(REPLY_STYLE.contains("没有新进展就只调用工具，不报开工或等待。"));
        opts.allow_tools = false;
        assert!(!system_prompt(&config, &opts).contains(TOOL_ROUTING));
        assert!(!system_prompt(&config, &opts).contains(SESSION_EXIT));
        opts.allow_tools = true;
        for kind in ["task"] {
            opts.kind = kind;
            assert!(!system_prompt(&config, &opts).contains(REPLY_STYLE) && !system_prompt(&config, &opts).contains(TOOL_ROUTING));
            assert!(!system_prompt(&config, &opts).contains(SESSION_EXIT));
        }
        // 会话中途出口只在 chat/foreground 且带工具时出现。
        opts.kind = "foreground";
        assert!(system_prompt(&config, &opts).contains(SESSION_EXIT));
    }

    #[test]
    fn rumi_duty_splits_independent_gap_into_new_card() {
        let duty = crate::prompts::duty::EMBEDDED_RUMI_DUTY;
        assert!(duty.contains("另建一张新卡独立跟进"), "{duty}");
        assert!(duty.contains("主卡按已达成的部分收尾"), "{duty}");
        assert!(duty.contains("不把全部差距回炉重派"), "{duty}");
    }

    #[test]
    fn opening_injection_caps_static_rules_at_eight_kib() {
        let dir = std::env::temp_dir().join(format!("rumi-opening-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = "规则正文。".repeat(1000);
        std::fs::write(dir.join("Rule-大规则.md"), format!("---\nscope: global\npriority: 1\n---\n{body}\n")).unwrap();
        std::fs::write(dir.join("Rule-小规则.md"), "---\nscope: global\npriority: 10\n---\n短规则。\n").unwrap();
        let text = rule_notes_block(&dir, &ChatConfig::default(), "rumi", "rumi");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.len() <= OPENING_MAX_BYTES, "{}", text.len());
        assert!(text.starts_with(NOTE_PARA_BLOCK), "{text}");
        assert!(text.contains("短规则。") && text.contains("另有 1 篇未展示：Rule-大规则") && !text.contains(&body), "{text}");
    }

    /// 固定 PARA 判据：五前缀、对齐既有族、按关系不按主题、命名格式、新增域先问用户。
    #[test]
    fn fixed_para_criteria_ship_in_opening_and_tool_description() {
        let description = crate::prompts::tools::note::DESCRIPTION;
        for text in [NOTE_PARA_BLOCK, description] {
            for part in [
                "`Rule-`＝Rules 硬规矩",
                "`R-`＝Resources 参考资料，不注入",
                "`P-`＝Projects",
                "`A-`＝Areas",
                "索引不是口径，动手前读全文",
                "`Archive-`＝Archives",
                "新建或改名前先",
                "list",
                "既有族",
                "按「我现在和它的关系」不按学科主题",
                "<前缀>-<域>-<主题>",
                "同族合并",
                "新增域先问用户",
            ] {
                assert!(text.contains(part), "缺 {part}：{text}");
            }
            assert!(!text.contains(concat!("硬规", "矩以")), "{text}");
        }
        assert!(NOTE_PARA_BLOCK.contains("归档，不注入、不进索引"), "开场判据要写全归档不进索引");
        let dir = std::env::temp_dir().join(format!("rumi-para-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = rule_notes_block(&dir, &ChatConfig::default(), "rumi", "rumi");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(empty, NOTE_PARA_BLOCK, "没有笔记也固定注入判据");
    }

    /// task lane 开场带工具速查要点（五个 rumi_ 工具 + MCP 会话直达 + shell 兜底），
    /// 在 8KiB 预算内、不挤掉技能清单；chat lane 不带，不允许工具也不带。
    #[test]
    fn task_lane_opening_carries_tool_guide_within_budget() {
        let config = ChatConfig::default();
        let mut opts = Opts::for_test();
        opts.kind = "task";
        opts.runner = "mac".to_string();
        opts.allow_tools = true;
        let guide = crate::prompts::texts::texts().task_tool_guide;
        let default_guide = crate::prompts::texts::DEFAULT_TASK_TOOL_GUIDE;
        let task = system_prompt(&config, &opts);
        println!("=== task lane 开场 {} / {} 字节 ===\n{task}\n=== end ===", task.len(), OPENING_MAX_BYTES);
        assert!(task.contains(&guide), "task lane 开场缺工具指引");
        for part in [
            "## 工具选择", "rumi_task", "rumi_note", "rumi_cron", "rumi_skill", "rumi_dsbot", "rumi_reach", "MCP 会话直达",
            "够不到才用 shell",
        ] {
            assert!(default_guide.contains(part), "内建缺省工具指引缺 {part}");
        }
        assert!(task.len() <= OPENING_MAX_BYTES, "task lane 开场超预算：{} > {OPENING_MAX_BYTES}", task.len());
        // 技能清单仍在且有条目，没被工具指引挤空。
        if let Some(pos) = task.find("## 可用技能") {
            let block = &task[pos..];
            assert!(block.lines().any(|line| line.starts_with("- ")), "技能清单被挤空：{block}");
        }
        // chat lane 仍用 TOOL_ROUTING，不带 task 专用指引。
        opts.kind = "chat";
        let chat = system_prompt(&config, &opts);
        assert!(chat.contains(TOOL_ROUTING) && !chat.contains(&guide));
        // 不允许工具时不带指引。
        opts.kind = "task";
        opts.allow_tools = false;
        assert!(!system_prompt(&config, &opts).contains(&guide));
    }
}
