use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use reqwest::Url;
use rig_agent::completion::PromptError;
use rig_agent::AgentBuilder;
use rig_core::message::ToolName;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::tool::DynamicTool;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::agent::llm::{Ev, Opts};
use crate::agent::local_model::ChatConfig;
use crate::agent::mid_compact::{summarize_or_cancel, Followups, MidCompactHook};
use crate::agent::rig_memory::{
    apply_compact, checkpoint_dir, is_context_overflow, load_checkpoint, load_turns, log_memory,
    plan_context, summary_prompts, MemorySettings,
};
use crate::agent::shell_timeout::ShellTimeoutSettings;
use crate::security::perm::PermissionPolicy;
use rumi_core::protocol::{ExecutionState, STOPPED};

// rig API 强制要求传入 usize；不设轮次上限，使用 usize::MAX。本层已无总耗时/连续失败刹车，
// 结束只依赖模型自行收口、上下文溢出处理与 cancel 路径。
const RIG_MAX_TURNS: usize = usize::MAX;

/// 交互线（`kind == "foreground"`）单轮预算。
///
/// 前台 job 之间互斥：一轮对话拖多久，后面所有对话都在排队。所以只给交互线加硬预算，
/// 任务线（后台）不受影响。超限即收口，并把「该转任务」的提示交给用户。
const FOREGROUND_MAX_TURNS: usize = 12;
const FOREGROUND_MAX_SECS: u64 = 180;
const FOREGROUND_BUDGET_HINT: &str = "交互线到了单轮预算上限，已收口（对话线互斥，继续拖会卡住后面的对话）。这件事建议转成任务跑：rumi_task create，或在输入框直接说「转成任务」。";

/// 人格句：rig 循环与 gateway 回退两条路径共用一份，避免两处硬编码各自漂移。
/// 写成宏是因为 `concat!` 只吃字面量，无法引用 const。
macro_rules! preamble_line {
    () => {
        "你是 rumi 的执行助手。输出可读结论，必要时给出下一步。"
    };
}

pub(crate) const PREAMBLE_LINE: &str = preamble_line!();

/// 职责正文：job 带来的优先；其次盘上 `bots/rumi/duty.md`（改盘下一轮即生效）；
/// 最后退回编译期内嵌，保证没人格文件也能启动。
pub(crate) fn duty_body(opts: &Opts) -> String {
    duty_body_in(crate::data_dir().as_deref(), opts)
}

/// 职责正文的取值顺序：job 带过来的 → 盘上 `bots/{bot}/duty.md` → 内嵌兜底。
pub(crate) fn duty_body_in(data: Option<&std::path::Path>, opts: &Opts) -> String {
    let duty = opts.duty.trim();
    if !duty.is_empty() {
        return duty.to_string();
    }
    let from_disk =
        data.and_then(|dir| crate::agent::tools::bot::read_duty(dir, rumi_core::protocol::RUMI));
    match from_disk {
        Some(text) => text.trim().to_string(),
        None => crate::agent::tools::bot::EMBEDDED_RUMI_DUTY
            .trim()
            .to_string(),
    }
}

/// 开场提示：人格句 → 职责正文 → 规则块。rig 循环与 gateway 回退共用一份，
/// 避免两条路径各自漂移。
pub(crate) fn system_prompt(config: &ChatConfig, opts: &Opts) -> String {
    compose_prompt(
        &crate::agent::tools::note::notes_dir(),
        config,
        &duty_body(opts),
        opts.rules_scope.trim(),
    )
}

/// 拼装本身：职责正文 → 规则块；`rules_scope` 非空时按执行器收窄规则块，
/// 空时沿用全局 `rule_notes_scope`（现状）。
pub(crate) fn compose_prompt(
    notes: &std::path::Path,
    config: &ChatConfig,
    duty: &str,
    rules_scope: &str,
) -> String {
    let mut text = format!("{}\n{}", PREAMBLE_LINE, duty);
    let mut render = config.rule_notes_opts();
    let scope = rules_scope.trim().to_ascii_lowercase();
    if !scope.is_empty() {
        render.scope = scope;
    }
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    let block = crate::agent::rule_notes::preamble_block_with(notes, cap, &render);
    if !block.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&block);
    }
    text
}

fn chat_additional_params(config: &ChatConfig) -> serde_json::Value {
    json!({
        "chat_template_kwargs": {
            "enable_thinking": config.enable_thinking
        }
    })
}

fn strip_think_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_start = &rest[start + "<think>".len()..];
        let Some(end) = after_start.find("</think>") else {
            out.push_str(&rest[start..]);
            break;
        };
        rest = &after_start[end + "</think>".len()..];
    }
    out
}

/// 失败回执：只有 5xx 追加私网/代理诊断，其余错误原样抛出。
fn failure_message(error: &str, config: &ChatConfig) -> String {
    let mut message = format!("Rig loop 失败：{error}");
    if is_gateway_5xx(&message) {
        if let Some(hint) = crate::agent::local_model::gateway_hint(config) {
            message.push('｜');
            message.push_str(&hint);
        }
    }
    message
}

/// 网关 5xx：只有这里会附加私网/代理诊断，其余错误原样抛出。
/// 判定靠状态码字面（`status 503` 与 `HTTP 503` 两种写法都有），不猜语义。
fn is_gateway_5xx(message: &str) -> bool {
    const PHRASES: [&str; 3] = ["Service Unavailable", "Bad Gateway", "Gateway Timeout"];
    if PHRASES.iter().any(|phrase| message.contains(phrase)) {
        return true;
    }
    ["status ", "HTTP "].iter().any(|prefix| {
        let mut rest = message;
        while let Some(at) = rest.find(prefix) {
            let tail = &rest[at + prefix.len()..];
            let code: String = tail.chars().take(3).collect();
            if matches!(code.as_str(), "500" | "502" | "503" | "504") {
                return true;
            }
            rest = tail;
        }
        false
    })
}

fn cleaned_answer_text(raw: &str) -> String {
    strip_think_blocks(raw).trim().to_string()
}

pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let _ = tx.send(Ev::Status("正在准备上下文".into())).await;
    let _ = tx.send(Ev::Execution(ExecutionState::Running)).await;
    let key = load_key(&config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let history_key = if opts.history_key.is_empty() {
        "room".to_string()
    } else {
        opts.history_key.clone()
    };
    let rmcp = crate::agent::rig_rmcp::load(opts.mcp_config.as_deref()).await;
    if let Some(first_warning) = rmcp.warnings.first() {
        let summary = if rmcp.warnings.len() == 1 {
            format!("MCP 警告：{first_warning}")
        } else {
            format!(
                "MCP 警告：{first_warning}（另 {} 条见日志）",
                rmcp.warnings.len() - 1
            )
        };
        let _ = tx.send(Ev::Milestone(summary)).await;
    }
    for warning in &rmcp.warnings {
        crate::log_err_here(warning);
    }
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let thread_task = crate::agent::task_thread::task_of_key(&history_key).map(str::to_owned);
    let turns = match (data, thread_task.as_deref()) {
        (Some(dir), Some(task_id)) => crate::agent::task_thread::load_turns(
            dir,
            task_id,
            &opts.asker,
            opts.source_job_id.as_deref(),
        ),
        (Some(dir), None) if !opts.asker.is_empty() || !opts.history_key.is_empty() => load_turns(
            &dir.join("hist.json"),
            if opts.history_key.is_empty() {
                "room"
            } else {
                &opts.history_key
            },
            &opts.asker,
            &opts.history_peer,
            &opts.runner,
        ),
        _ => Vec::new(),
    };
    // 在跑的 job 都接执行途中的追问：任务线、对话线都在下一次模型调用边界插入。
    // 计划回执同口径：任何被委托的 job 都要收，否则模型永远不知道计划没落卡。
    let followups = Followups::for_job(opts.source_job_id.clone(), opts.source_job_id.clone());
    let _inbox = InboxGuard(followups.job_id());
    let _notice_inbox = PlanNoticeGuard(opts.source_job_id.clone());
    let checkpoint = data.and_then(|dir| {
        if opts.history_key.is_empty() && opts.asker.is_empty() {
            None
        } else {
            let key = if opts.history_key.is_empty() {
                "room"
            } else {
                opts.history_key.as_str()
            };
            load_checkpoint(&checkpoint_dir(dir), key)
        }
    });
    let ckpt_dir = data.map(checkpoint_dir);
    let mut pending_feedback: Option<String> = None;
    let shell_timeout = ShellTimeoutSettings::from_config(config);

    let core_tools = crate::agent::tools::advertised_rig_for_session(
        opts.kind,
        opts.allow_tools,
        &opts.cwd,
        shell_timeout,
        opts.task_id.as_deref(),
        opts.source_job_id.as_deref(),
    );
    let mcp_tools = if opts.allow_tools {
        rmcp.tools.clone()
    } else {
        Vec::new()
    };
    let mut tool_face = ToolFace::new(core_tools, mcp_tools);
    let mind_hint = tool_face.mind_document_hint(&opts.prompt, rmcp.mind_read_tool.as_ref());

    let mut overflowed = false;
    loop {
        // 工具面每轮重建：按需装载的 MCP 工具下一轮就进 schema。
        let (tools, deferred) = tool_face.split();
        let tools_blob = compose_tools_blob(&tools);
        let mut preamble = system_prompt(config, opts);
        if let Some(hint) = &mind_hint {
            preamble.push_str(hint);
        }
        preamble.push_str(&deferred_tools_block(&deferred));
        let agent = AgentBuilder::new(model.clone())
            .preamble(&preamble)
            .additional_params(chat_additional_params(config))
            .dynamic_tools(tools.clone())
            .add_hook(MidCompactHook::new(
                config.clone(),
                settings,
                cancel.clone(),
                tx.clone(),
                opts.rec.clone(),
                followups.clone(),
                opts.kind == "chat",
            ))
            .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
                tx.clone(),
                opts.rec.clone(),
                // 任务 lane 的 `rumi_plan` 要落卡；对话/交互 lane 由 mid-compact 转卡，
                // hub 也不收这两个 lane 的计划（ClientMsg::Plan 只认 `!job.chat`）。
                !crate::agent::tools::is_session_lane(opts.kind),
            ))
            .build();

        let started = Instant::now();
        let mut prepared = plan_context(
            settings,
            &preamble,
            &tools_blob,
            &turns,
            &opts.prompt,
            &opts.asker,
            &opts.runner,
            &history_key,
            checkpoint.clone(),
            overflowed,
        );
        // 整轮重来时，已插入的追问并入新一轮起始历史，不丢、不重复。
        prepared.history.extend(followups.take_messages());
        if let Some(feedback) = pending_feedback.take() {
            prepared
                .history
                .push(rig_core::message::Message::user(feedback));
        }
        if prepared.pending.is_some() {
            let _ = tx.send(Ev::Milestone("正在压缩会话上下文".into())).await;
            match compact_with_gateway(config, cancel, &mut prepared, ckpt_dir.as_deref()).await {
                Ok(()) => {}
                Err(_) => {
                    // Keep the already-planned fallback history; do not fail the turn.
                }
            }
        }
        prepared.elapsed_ms = started.elapsed().as_millis() as u64;
        log_memory(
            opts.rec.as_ref(),
            &prepared,
            overflowed,
            tools.len(),
            deferred.len(),
            tools_blob.chars().count(),
        );

        let foreground = opts.kind == "foreground";
        let mut run = agent.prompt(opts.prompt.as_str()).max_turns(if foreground {
            FOREGROUND_MAX_TURNS
        } else {
            RIG_MAX_TURNS
        });
        if !prepared.history.is_empty() {
            run = run.history(prepared.history);
        }
        let result = if foreground {
            tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Err(STOPPED.into());
                }
                result = tokio::time::timeout(Duration::from_secs(FOREGROUND_MAX_SECS), run) => {
                    match result {
                        Ok(result) => result,
                        Err(_) => return Err(FOREGROUND_BUDGET_HINT.into()),
                    }
                }
            }
        } else {
            tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Err(STOPPED.into());
                }
                result = run => result,
            }
        };
        match result {
            Ok(response) => {
                let answer = cleaned_answer_text(&response.output());
                if answer.is_empty() {
                    return Err("Rig loop 返回空回复".into());
                }
                let _ = tx.send(Ev::Replace(answer.clone())).await;
                return Ok(answer);
            }
            Err(error) => {
                // 让位收口不是失败：hub 已经把这一轮快照成任务卡，这里只回一行回执，
                // 让对话 lane 立刻空出来给新消息。
                if let Some(card_id) = yielded_card(&error.to_string()) {
                    let receipt = format!("上一件事已转任务 {card_id}，结论会回到这里");
                    let _ = tx.send(Ev::Replace(receipt.clone())).await;
                    return Ok(receipt);
                }
                let message = failure_message(&error.to_string(), config);
                if !overflowed && is_context_overflow(&message) {
                    overflowed = true;
                    continue;
                }
                if let Some(feedback) = tool_face.activate(&error) {
                    // 按需工具：装载后重跑一轮，不算换路失败。
                    pending_feedback = Some(feedback);
                    continue;
                }
                if let Some(feedback) = handle_unknown_tool_call(&error, &rmcp) {
                    // 只把「这个工具不可用」回灌给模型，不设次数上限：换不换路是模型的事。
                    pending_feedback = Some(feedback);
                    continue;
                }
                return Err(message);
            }
        }
    }
}

/// 本轮结束时清掉该 job 的追问收件箱；没来得及插入的由 hub 另行续跑。
struct InboxGuard(Option<String>);

impl Drop for InboxGuard {
    fn drop(&mut self) {
        if let Some(job_id) = &self.0 {
            crate::agent::followup::clear(job_id);
        }
    }
}

/// 本轮结束就丢掉没插入的计划回执：计划属于本轮，旧原因下一轮不再成立。
struct PlanNoticeGuard(Option<String>);

impl Drop for PlanNoticeGuard {
    fn drop(&mut self) {
        if let Some(job_id) = &self.0 {
            crate::agent::plan_notice::clear(job_id);
        }
    }
}

/// 从 rig 的停止原因里取出让位卡号：`Stop(前缀+卡号)` 是本层自己发起的收口。
fn yielded_card(reason: &str) -> Option<&str> {
    let tail = reason
        .split(crate::agent::followup::YIELD_STOP_PREFIX)
        .nth(1)?;
    let card_id = tail.split_whitespace().next().unwrap_or("").trim();
    (!card_id.is_empty()).then_some(card_id)
}

/// 估算用的工具编码：按这一轮真正下发的 schema 序列化，含 MCP 工具。
///
/// 旧实现只序列化 rumi 核心工具、MCP 侧仅追加一行名字，少算约 100KB（≈27K token），
/// 压缩阈值因此永远达不到，历史一路涨到超窗（实测 13.6% 请求超 128K）。
fn compose_tools_blob(tools: &[DynamicTool]) -> String {
    let definitions: Vec<serde_json::Value> = tools
        .iter()
        .map(|tool| {
            let definition = tool.definition();
            json!({
                "name": definition.name.as_str(),
                "description": definition.description,
                "parameters": definition.parameters,
            })
        })
        .collect();
    serde_json::to_string(&definitions).unwrap_or_default()
}

/// MCP 工具数超过这个值才转两级加载：常驻 rumi 与编码工具，MCP 只列名字。
/// 阈值取 8：小规模安装（一两个 server、几个工具）schema 只有几 KB，
/// 为省这点体积付出的首调往返不划算。
const DEFER_MCP_TOOLS_MIN: usize = 8;

/// 本轮的工具面：rumi 核心与编码工具常驻，MCP 工具按需装载。
struct ToolFace {
    core: Vec<DynamicTool>,
    mcp: Vec<DynamicTool>,
    active: BTreeSet<String>,
}

impl ToolFace {
    fn new(core: Vec<DynamicTool>, mcp: Vec<DynamicTool>) -> Self {
        let mut active = BTreeSet::new();
        if mcp.len() < DEFER_MCP_TOOLS_MIN {
            for tool in &mcp {
                active.insert(tool.name().as_str().to_string());
            }
        }
        Self { core, mcp, active }
    }

    fn mind_document_hint(&mut self, prompt: &str, reader: Option<&ToolName>) -> Option<String> {
        let reader = reader.filter(|name| self.mcp.iter().any(|tool| tool.name() == *name))?;
        let ids: BTreeSet<String> = crate::links::urls(prompt)
            .filter_map(|url| crate::links::mind_document_id(&url).map(str::to_owned))
            .collect();
        if ids.is_empty() {
            return None;
        }
        self.active.insert(reader.to_string());
        let ids = ids.into_iter().collect::<Vec<_>>().join("、");
        Some(format!(
            "\n执行提示：需要读取本轮 Mind 文档时，先调用 `{reader}`，每次在 `resourceId` 填一个文档 ID：{ids}。读取失败就回报工具错误，不要改派 AIDE。"
        ))
    }

    /// 这一轮下发的工具，以及被压成名字清单的 MCP 工具名。
    fn split(&self) -> (Vec<DynamicTool>, Vec<String>) {
        let mut tools = self.core.clone();
        let mut deferred = Vec::new();
        for tool in &self.mcp {
            let name = tool.name().as_str();
            if self.active.contains(name) {
                tools.push(tool.clone());
            } else {
                deferred.push(name.to_string());
            }
        }
        deferred.sort();
        (tools, deferred)
    }

    /// 模型按名调了没展开的工具：装载它，下一轮即可正常调用。
    fn activate(&mut self, error: &PromptError) -> Option<String> {
        let PromptError::UnknownToolCall { tool_name, .. } = error else {
            return None;
        };
        let known = self
            .mcp
            .iter()
            .any(|tool| tool.name().as_str() == tool_name.as_str());
        if !known || !self.active.insert(tool_name.to_string()) {
            return None;
        }
        Some(format!(
            "工具 `{tool_name}` 已按需装载，现在可以直接调用它；请重新发起这次调用。"
        ))
    }
}

/// 名字清单：告诉模型这些工具存在、可以按名调，但不下发 schema。
fn deferred_tools_block(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "\n# 按需工具（只列名字，schema 未展开）：{}\n用到其中某个工具时直接按名字调用，系统会自动装载后重试，不需要事先申请。\n",
        names.join(",")
    )
}

fn handle_unknown_tool_call(
    error: &PromptError,
    rmcp: &crate::agent::rig_rmcp::Loaded,
) -> Option<String> {
    let PromptError::UnknownToolCall { tool_name, .. } = error else {
        return None;
    };
    let policy = crate::security::perm::load(crate::data_dir());
    let exists_in_rmcp = rmcp
        .tools
        .iter()
        .any(|tool| tool.name().as_str() == tool_name);
    let exists_in_system = crate::agent::tools::tool_exists_in_system(tool_name) || exists_in_rmcp;
    if exists_in_system && !exists_in_rmcp && !policy.allow(tool_name) {
        return Some(format!(
            "工具 `{tool_name}` 在当前权限策略中被拒绝，请不要调用它；在不使用该工具的前提下继续完成这次回答。"
        ));
    }
    if !exists_in_system {
        return Some(format!(
            "当前系统没有工具 `{tool_name}`，请不要再调用它；改用已可用工具或直接给出无需该工具的回答。"
        ));
    }
    Some(format!(
        "工具 `{tool_name}` 在当前会话不可用，请不要调用它；改用已可用工具或直接给出无需该工具的回答。"
    ))
}

async fn compact_with_gateway(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    prepared: &mut crate::agent::rig_memory::PreparedContext,
    checkpoint_dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(pending) = prepared.pending.as_ref() else {
        return Ok(());
    };
    let prompts = summary_prompts(&pending.preparation)?;
    let history =
        summarize_or_cancel(config, cancel, &prompts.history.0, &prompts.history.1).await?;
    let prefix = match &prompts.turn_prefix {
        Some((system, user)) => Some(summarize_or_cancel(config, cancel, system, user).await?),
        None => None,
    };
    if !apply_compact(prepared, history, prefix, checkpoint_dir) {
        return Err("摘要为空或应用失败".into());
    }
    Ok(())
}

fn load_key(key_file: &str) -> Result<String, String> {
    // 先 rumi.key 的 llm 键，再 key_file 指的文件。
    if let Some(key) = crate::data_dir().and_then(|data| crate::config::llm_key(data, key_file)) {
        return Ok(key);
    }
    let path = resolve_home_path(key_file)?;
    let key = std::fs::read_to_string(path).map_err(|error| format!("llm.key 读不了：{error}"))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("llm.key 为空".into());
    }
    Ok(key)
}

fn resolve_home_path(path: &str) -> Result<PathBuf, String> {
    if let Some(home_relative) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or("HOME 未设置")?;
        Ok(PathBuf::from(home).join(home_relative))
    } else {
        Ok(PathBuf::from(path))
    }
}

fn base_url_from_chat_url(url: &str) -> Result<String, String> {
    let mut parsed = Url::parse(url).map_err(|error| format!("llm.url 无效：{error}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("llm.url 不支持内嵌用户名或密码".into());
    }
    let path = parsed.path().to_string();
    let base_path = path
        .strip_suffix("/chat/completions")
        .ok_or("llm.url 必须指向 /chat/completions")?;
    let base_path = if base_path.is_empty() { "/" } else { base_path };
    parsed.set_path(base_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(trim_trailing_slash(parsed).to_string())
}

fn trim_trailing_slash(mut url: Url) -> Url {
    if url.path() != "/" {
        let trimmed = url.path().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            url.set_path(&trimmed);
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    const MIND_DOC_ID: &str = "01234567-89ab-cdef-0123-456789abcdef";

    fn mock_mcp_tool(name: &str) -> DynamicTool {
        DynamicTool::new(ToolName::new(name).unwrap(), "", json!({}), |_| {
            Box::pin(async { Ok(rig_core::tool::ToolOutput::text("")) })
        })
    }

    #[test]
    fn mind_link_advertises_only_the_loaded_reader() {
        let reader = mock_mcp_tool("published_mind_reader");
        let name = reader.name().clone();
        let mut mcp = vec![reader];
        mcp.extend((1..DEFER_MCP_TOOLS_MIN).map(|i| mock_mcp_tool(&format!("other_{i}"))));
        let mut face = ToolFace::new(Vec::new(), mcp);
        let prompt =
            format!("读一下 （https://mind.maxiot-inc.com/docs/{MIND_DOC_ID}/?from=chat）。");

        assert!(face.split().0.is_empty());
        let hint = face.mind_document_hint(&prompt, Some(&name)).unwrap();
        assert!(hint.contains(&format!("`{name}`")));
        assert!(hint.contains("`resourceId`"));
        assert!(hint.contains(MIND_DOC_ID));
        let (active, deferred) = face.split();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name(), &name);
        assert_eq!(deferred.len(), DEFER_MCP_TOOLS_MIN - 1);
    }

    #[test]
    fn mind_hint_ignores_invalid_links_and_unavailable_readers() {
        let reader = mock_mcp_tool("get_document");
        let name = reader.name().clone();
        let mut face = ToolFace::new(Vec::new(), vec![reader]);
        let valid = format!("https://mind.maxiot-inc.com/docs/{MIND_DOC_ID}");
        for invalid in [
            format!("https://mind.maxiot-inc.com.evil.example/docs/{MIND_DOC_ID}"),
            format!("{valid}/edit"),
            "https://mind.maxiot-inc.com/docs/not-a-uuid".into(),
        ] {
            assert!(face.mind_document_hint(&invalid, Some(&name)).is_none());
        }
        assert!(face.mind_document_hint(&valid, None).is_none());
        let mut no_tools = ToolFace::new(Vec::new(), Vec::new());
        assert!(no_tools.mind_document_hint(&valid, Some(&name)).is_none());
    }

    fn temp_notes(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rumi-rigloop-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn write_rule(notes: &std::path::Path, name: &str, heading: &str) {
        let body = format!("---\nsummary: {heading}\n---\n## 1 {heading}\n\n判据一句话。\n");
        std::fs::write(notes.join(name), body).expect("写规则笔记");
    }

    /// 开场顺序固定：人格句 → duty 正文 → 规则块；规则块按 job 的执行器 scope 收窄。
    #[test]
    fn preamble_puts_duty_first_and_narrows_rules_by_scope() {
        let notes = temp_notes("preamble");
        write_rule(&notes, "R-Copilot-改代码.md", "worktrees 改代码");
        write_rule(&notes, "R-Runner-回报.md", "回报格式");
        let config = ChatConfig::default();
        let text = compose_prompt(&notes, &config, "duty 正文：代码执行器", "copilot");
        assert!(text.starts_with(PREAMBLE_LINE), "首条仍是人格句");
        let duty_at = text.find("duty 正文：代码执行器").expect("duty 进开场");
        let copilot_at = text.find("worktrees 改代码").expect("本执行器的规则进开场");
        assert!(duty_at < copilot_at, "顺序 duty → 规则块");
        assert!(
            !text.contains("回报格式"),
            "别的执行器的规则不进这张卡的开场：{text}"
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// duty 取值顺序：job 带过来的 → 盘上 `bots/rumi/duty.md`（改盘即生效）→ 内嵌兜底。
    #[test]
    fn duty_body_prefers_job_then_disk_then_embedded() {
        let data = temp_notes("duty-body");
        let mut opts = crate::agent::llm::Opts::for_test();
        assert_eq!(
            duty_body_in(Some(&data), &opts),
            crate::agent::tools::bot::EMBEDDED_RUMI_DUTY.trim(),
            "盘上没有 duty 时走内嵌兜底"
        );
        std::fs::create_dir_all(data.join("bots/rumi")).expect("建 duty 目录");
        std::fs::write(data.join("bots/rumi/duty.md"), "# rumi\n盘上人格\n").expect("写 duty");
        assert_eq!(duty_body_in(Some(&data), &opts), "# rumi\n盘上人格");
        opts.duty = "job 带来的 duty".into();
        assert_eq!(duty_body_in(Some(&data), &opts), "job 带来的 duty");
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 没有 rules_scope 时保持现状：全量注入，不退化成空规则块。
    #[test]
    fn empty_scope_keeps_every_rule() {
        let notes = temp_notes("scope-empty");
        write_rule(&notes, "R-Copilot-改代码.md", "worktrees 改代码");
        write_rule(&notes, "R-Runner-回报.md", "回报格式");
        let config = ChatConfig::default();
        let text = compose_prompt(&notes, &config, "duty 正文", "");
        assert!(text.contains("worktrees 改代码"));
        assert!(text.contains("回报格式"));
        let _ = std::fs::remove_dir_all(&notes);
    }
}
