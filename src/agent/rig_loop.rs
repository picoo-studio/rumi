use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use reqwest::Url;
use rig_agent::completion::PromptError;
use rig_agent::AgentBuilder;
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

pub(crate) const RIG_PREAMBLE: &str =
    concat!(preamble_line!(), "\n", include_str!("../../agents/rumi.md"));

fn session_preamble(config: &ChatConfig) -> String {
    let mut text = RIG_PREAMBLE.to_string();
    let cap = usize::try_from(config.rule_notes_preamble_max_chars).unwrap_or(usize::MAX);
    let block = crate::agent::rule_notes::preamble_block_with(
        &crate::agent::tools::note::notes_dir(),
        cap,
        &config.rule_notes_opts(),
    );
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
    let model_ids = crate::agent::model_catalog::available_ids(&base_url, &key).await;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let history_key = if opts.history_key.is_empty() {
        "room".to_string()
    } else {
        opts.history_key.clone()
    };
    let crate::agent::rig_rmcp::Loaded {
        tools: rmcp_tools,
        connections: rmcp_connections,
        warnings: rmcp_warnings,
    } = crate::agent::rig_rmcp::load(opts.mcp_config.as_deref()).await;
    for warning in &rmcp_warnings {
        crate::log_err_here(warning);
    }
    let rmcp = crate::agent::rig_rmcp::Loaded {
        tools: rmcp_tools,
        connections: Vec::new(),
        warnings: Vec::new(),
    };
    let _rmcp_connections = rmcp_connections;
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
    let mcp_tools = if opts.allow_tools && opts.kind != "foreground" {
        rmcp.tools.clone()
    } else {
        Vec::new()
    };
    let mut tool_face = ToolFace::new(core_tools, mcp_tools);

    let mut overflowed = false;
    loop {
        // 工具面每轮重建：按需装载的 MCP 工具下一轮就进 schema。
        let (tools, deferred) = tool_face.split();
        let tools_blob = compose_tools_blob(&tools);
        let mut preamble = session_preamble(config);
        preamble.push_str(&crate::agent::model_catalog::block(&model_ids));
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
    use crate::agent::rig_rmcp::Loaded;

    /// 让位收口不是失败：停止原因里要能取回接管写入权的卡号。
    /// 用户看到的那一句：503 加私网网关时，必须自带修法。
    #[test]
    fn failure_message_carries_proxy_hint_for_private_gateway_503() {
        let config: ChatConfig = serde_json::from_str(
            r#"{"url":"http://100.83.197.97:3425/v1/chat/completions","model":"m","key_file":"./k"}"#,
        )
        .unwrap();
        let message = failure_message(
            "ProviderResponseError: status 503 Service Unavailable:",
            &config,
        );
        assert!(message.starts_with("Rig loop 失败：ProviderResponseError"));
        assert!(message.contains("100.83.197.97"));
        assert!(message.contains("100.64.0.0/10"));

        let config: ChatConfig = serde_json::from_str(
            r#"{"url":"https://llm-gw.example.com/v1/chat/completions","model":"m","key_file":"./k"}"#,
        )
        .unwrap();
        assert_eq!(
            failure_message("ProviderResponseError: status 503:", &config),
            "Rig loop 失败：ProviderResponseError: status 503:"
        );
    }

    /// 5xx 才需要附私网/代理诊断，别的错误要原样抛出，不能都被括进去。
    #[test]
    fn only_gateway_5xx_triggers_proxy_diagnosis() {
        for message in [
            "Rig loop 失败：ProviderResponseError: status 503 Service Unavailable:",
            "网关 HTTP 502",
            "status 504",
        ] {
            assert!(is_gateway_5xx(message), "{message}");
        }
        for message in [
            "status 401 Unauthorized",
            "status 413 Payload Too Large",
            "User quota exhausted",
            "",
        ] {
            assert!(!is_gateway_5xx(message), "{message}");
        }
    }

    #[test]
    fn yield_stop_reason_maps_back_to_the_card() {
        let reason = format!(
            "{}1a23976b053-46b",
            crate::agent::followup::YIELD_STOP_PREFIX
        );
        assert_eq!(yielded_card(&reason), Some("1a23976b053-46b"));
        assert!(yielded_card("Rig loop 失败：网关 HTTP 500").is_none());
        assert!(yielded_card("").is_none());
    }

    #[test]
    fn rig_preamble_includes_slim_rumi_rules() {
        assert!(RIG_PREAMBLE.contains("rumi 是编排工作台"));
        // 骨架上限 1.8KB（当前约 414B）。这是硬闸——`agents/` 编进二进制
        // （`include_str!`），改一次要重编重起；行为判据不写进骨架，避免提示词与笔记各存一套。
        // 要加内容先删冗余，不要抬这个上限。
        assert!(
            RIG_PREAMBLE.len() <= 1_780,
            "RIG_PREAMBLE is {} B",
            RIG_PREAMBLE.len()
        );
    }

    #[test]
    fn strips_chat_completion_suffix() {
        let base = base_url_from_chat_url("https://example.com/v1/chat/completions").unwrap();
        assert_eq!(base, "https://example.com/v1");
    }

    #[test]
    fn rejects_non_chat_completion_url() {
        assert!(base_url_from_chat_url("https://example.com/v1/responses").is_err());
    }

    #[test]
    fn rig_loop_turn_limit_is_effectively_unbounded() {
        assert_eq!(RIG_MAX_TURNS, usize::MAX);
        assert!(RIG_MAX_TURNS > 6);
    }

    #[test]
    fn chat_additional_params_includes_enable_thinking_true() {
        let config = ChatConfig {
            enable_thinking: true,
            ..ChatConfig::default()
        };
        let params = chat_additional_params(&config);
        assert_eq!(
            params
                .get("chat_template_kwargs")
                .and_then(|v| v.get("enable_thinking"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn chat_additional_params_includes_enable_thinking_false_by_default() {
        let config = ChatConfig::default();
        let params = chat_additional_params(&config);
        assert_eq!(
            params
                .get("chat_template_kwargs")
                .and_then(|v| v.get("enable_thinking"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    #[test]
    fn cleaned_answer_text_strips_think_block_and_keeps_body() {
        let raw = "  <think>fictional chain</think>\n\nfictional final answer  ";
        assert_eq!(cleaned_answer_text(raw), "fictional final answer");
    }

    #[test]
    fn cleaned_answer_text_keeps_plain_body() {
        let raw = "  fictional plain answer  ";
        assert_eq!(cleaned_answer_text(raw), "fictional plain answer");
    }

    fn unknown_error(tool_name: &str) -> PromptError {
        PromptError::UnknownToolCall {
            tool_name: tool_name.to_string(),
            available_tools: Vec::new(),
            allowed_tools: Vec::new(),
            chat_history: Vec::new(),
        }
    }

    fn empty_rmcp() -> Loaded {
        Loaded {
            tools: Vec::new(),
            connections: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn unknown_missing_tool_returns_feedback() {
        let feedback = handle_unknown_tool_call(&unknown_error("fictional_tool"), &empty_rmcp())
            .expect("feedback");
        assert!(feedback.contains("当前系统没有工具"));
        assert!(feedback.contains("fictional_tool"));
    }

    #[test]
    fn unknown_policy_denied_tool_returns_feedback() {
        let feedback =
            handle_unknown_tool_call(&unknown_error("rumi_aide"), &empty_rmcp()).expect("feedback");
        // 无 permissions.json（测试环境通常未配置）时策略全放行，该工具存在但不在本会话广告集。
        // 有允许名单且未列入时则提示策略拒绝。两种反馈都告知不要再调用。
        assert!(
            feedback.contains("权限策略中被拒绝") || feedback.contains("当前会话不可用"),
            "{feedback}"
        );
        assert!(feedback.contains("rumi_aide"));
    }

    #[test]
    fn unknown_mcp_tool_not_loaded_is_missing() {
        let feedback = handle_unknown_tool_call(
            &unknown_error("mcp_fictional_weather_forecast"),
            &empty_rmcp(),
        )
        .expect("feedback");
        assert!(feedback.contains("当前系统没有工具"));
    }

    fn fake_tool(name: &str) -> DynamicTool {
        DynamicTool::new(
            rig_core::message::ToolName::new(name).expect("valid tool name"),
            "fictional description",
            json!({
                "type":"object",
                "properties":{"fictional_param":{"type":"string","description":"fictional"}}
            }),
            |_| Box::pin(async { Ok(rig_core::tool::ToolOutput::text("fictional result")) }),
        )
    }

    /// 估算必须看到真正下发的 schema：只算名字会少算 100KB，压缩阈值永远达不到。
    #[test]
    fn tools_blob_serializes_real_schema_not_just_names() {
        let blob = compose_tools_blob(&[fake_tool("mcp_fictional_wide_schema")]);
        assert!(blob.contains("mcp_fictional_wide_schema"));
        assert!(blob.contains("fictional_param"));
        assert!(blob.contains("fictional description"));
        assert!(blob.len() > 100, "blob is {} B", blob.len());
    }

    #[test]
    fn small_mcp_set_is_advertised_eagerly() {
        let core = vec![fake_tool("rumi_task")];
        let mcp: Vec<DynamicTool> = (0..3)
            .map(|i| fake_tool(&format!("mcp_t{o}", o = i)))
            .collect();
        let face = ToolFace::new(core, mcp);
        let (tools, deferred) = face.split();
        assert_eq!(tools.len(), 4);
        assert!(deferred.is_empty());
    }

    #[test]
    fn large_mcp_set_is_deferred_until_called() {
        let core = vec![fake_tool("rumi_task")];
        let mcp: Vec<DynamicTool> = (0..DEFER_MCP_TOOLS_MIN)
            .map(|i| fake_tool(&format!("mcp_t{o}", o = i)))
            .collect();
        let mut face = ToolFace::new(core, mcp);
        let (tools, deferred) = face.split();
        assert_eq!(tools.len(), 1, "只有常驻工具");
        assert_eq!(deferred.len(), DEFER_MCP_TOOLS_MIN);

        let feedback = face.activate(&unknown_error("mcp_t3")).expect("feedback");
        assert!(feedback.contains("已按需装载"));
        let (tools, deferred) = face.split();
        assert_eq!(tools.len(), 2);
        assert_eq!(deferred.len(), DEFER_MCP_TOOLS_MIN - 1);

        // 重复激活不再回灌，系统外工具不激活：两者都不能让循环空转。
        assert!(face.activate(&unknown_error("mcp_t3")).is_none());
        assert!(face.activate(&unknown_error("fictional_absent")).is_none());
    }

    #[test]
    fn deferred_block_lists_names_only() {
        assert!(deferred_tools_block(&[]).is_empty());
        let block = deferred_tools_block(&["a".to_string(), "b".to_string()]);
        assert!(block.contains("a,b"));
        assert!(block.contains("按需"));
    }

    /// 手工探测用：量一遍真实工具面体积（需联网连 MCP）。
    /// `cargo test --lib probe_tool_schema_sizes -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn probe_tool_schema_sizes() {
        let path = std::env::var("RUMI_PROBE_MCP")
            .unwrap_or_else(|_| format!("{}/.rumi/mcp.json", std::env::var("HOME").unwrap()));
        let body = std::fs::read_to_string(&path).expect("read mcp.json");
        let loaded = crate::agent::rig_rmcp::load(Some(&body)).await;
        println!("warnings {:?}", loaded.warnings);
        let core = crate::agent::tools::advertised_rig_for_session(
            "task",
            true,
            std::path::Path::new("/tmp"),
            ShellTimeoutSettings::from_config(&ChatConfig::default()),
            None,
            None,
        );
        println!(
            "core {} tools {} B",
            core.len(),
            compose_tools_blob(&core).len()
        );
        println!(
            "mcp  {} tools {} B",
            loaded.tools.len(),
            compose_tools_blob(&loaded.tools).len()
        );
        let face = ToolFace::new(core, loaded.tools);
        let (tools, deferred) = face.split();
        println!(
            "eager {} tools {} B + deferred names {} ({} B)",
            tools.len(),
            compose_tools_blob(&tools).len(),
            deferred.len(),
            deferred_tools_block(&deferred).len()
        );
    }
}
