//! Shared Rig turn streaming for TUI and headless execution.

use std::sync::{Arc, Mutex};
use std::{io::Write, path::PathBuf, time::Instant};

use futures::StreamExt;
use rig_agent::agent::{
    Agent, AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, ModelSelection, ModelSelectionAction, MultiTurnStreamItem, OutcomeAction,
    OutcomeEvent, RequestPatch,
};
use rig_agent::run::{InvalidToolCallAction, InvalidToolCallContext, InvalidToolCallReason};
use rig_agent::tool::server::ToolServerHandle;
use rig_core::message::{Message, Text, ToolCall, ToolResult, UserContent};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;

pub(crate) enum AgentMsg {
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningSummary { seq: u64, text: String },
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    /// 中途断流续跑前把已吐出的半截流式正文落行，不清空本轮已完成的工具与文字。
    SegmentFlush,
    Finished { output: String, messages: Vec<Message> },
    Failed(String),
    UpdateDone(Result<String, String>),
    /// 后台检查：主线远端有没有当前二进制之外的提交（`update::watch` 发）。
    UpdateAvailable(bool),
    CompactDone(Result<crate::compact::Compaction, String>),
    BrowserOpenFailed(String),
}

const MAX_PROVIDER_RETRIES: usize = 3;

/// 一轮生成中间插的话，由 [`ContextHook`] 在下一次模型调用前追到历史尾部。
pub(crate) type SteerQueue = Arc<Mutex<Vec<String>>>;

/// 一次 run 的机器可读统计（`run --trace` 落盘就是它）：模型调用数与耗时、provider 实报 token。
/// 每次模型调用必定先经 [`ContextHook`]，故在 hook 里累加，不在流式事件里重复计数。
#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) calls: usize,
    pub(crate) model_ms: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    /// 最近一次模型调用的输入 token（＝当次请求的上下文长度，含缓存命中的那部分；
    /// 与 magpie 的 `in + cache_read` 同源）；底栏右端显示它，不是累加。
    pub(crate) context_tokens: u64,
    /// 上一次模型调用的开始时刻，用来算 `model_ms`。
    pub(crate) pending_at: Option<Instant>,
}

pub(crate) type StatsHandle = Arc<Mutex<Stats>>;

/// 家目录（`$HOME`）；提示词脱敏要用，拿不到时返回 `None`。
pub(crate) fn home_dir() -> Option<String> { std::env::var("HOME").ok() }

/// 把文本里的家目录前缀换成 `~`：进提示词的路径不带出用户名与本机绝对路径（工具的 `~/` 本身可解析）。
/// 只在启动拼 preamble 与 MCP 握手时各跑一次，不在每轮热路径；文本里没有家目录前缀时原样返回。
pub(crate) fn redact_home(text: &str, home: Option<&str>) -> String {
    let Some(home) = home.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty()) else { return text.to_string() };
    if text.contains(home) { text.replace(home, "~") } else { text.to_string() }
}

/// 单个工具返回进历史前的字符上限：超限整份落 `cache/tool-out/`，历史里只留头尾摘要 + 路径。
const TOOL_OUTPUT_MAX_CHARS: usize = 16_000;
const TOOL_OUTPUT_HEAD: usize = 4_000;
const TOOL_OUTPUT_TAIL: usize = 2_000;

/// 每次模型调用前把排队中的插话追到历史尾部，把已加载 MCP server 的 instructions 拼到 preamble 后面，并收集调用统计。
pub(crate) struct ContextHook {
    steer: SteerQueue,
    stats: StatsHandle,
    /// 基础 preamble（启动时那份）；有 server instructions 时以它为头拼接，没有就原样不发 patch。
    preamble: String,
    /// 当前模型标签（与 TUI 的 `/model` 共享）：每次模型调用前选它；`None` 就用 agent 自己的默认模型。
    model: Option<crate::models::CurrentModel>,
    /// 动态工具注册表（懒加载 MCP 用）：模型叫了未展开的 `<server>__<tool>` 时可在 `on_invalid_tool_call` 里顺手展开。
    tools: Option<ToolServerHandle>,
}

impl ContextHook {
    pub(crate) fn new(steer: SteerQueue, stats: StatsHandle, preamble: String) -> Self {
        Self { steer, stats, preamble, model: None, tools: None }
    }

    /// 接上 `/model` 的共享槽（`main` 建 agent 时给；单测不给也能用，`on_model_select` 就回落 `Continue`）。
    pub(crate) fn with_model(mut self, model: crate::models::CurrentModel) -> Self {
        self.model = Some(model);
        self
    }

    /// 接上动态工具注册表（`recipe` 建 agent 时给）。
    pub(crate) fn with_tools(mut self, tools: ToolServerHandle) -> Self {
        self.tools = Some(tools);
        self
    }

    /// 此刻该用的模型标签；没接槽或槽里是空串就返回 `None`（沿用默认模型）。
    fn selected_label(&self) -> Option<String> {
        let label = self.model.as_ref()?.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (!label.trim().is_empty()).then_some(label)
    }

    /// 把已加载 server 的 instructions 追到 preamble 后面；没有说明时返回 `None`，不覆盖 agent 默认 preamble。
    fn patched_preamble(&self) -> Option<String> {
        let block = crate::mcp_instructions_block();
        if block.is_empty() { return None; }
        Some(format!("{}{}", self.preamble, block))
    }

    /// 有插话时把它们接在历史尾部返回完整历史；没有插话返回 `None`，请求原样发出。
    fn steered(&self, history: &[Arc<Message>]) -> Option<Vec<Arc<Message>>> {
        let pending: Vec<String> = self.steer.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        if pending.is_empty() {
            return None;
        }
        let mut out = history.to_vec();
        out.extend(pending.iter().map(|text| Arc::new(Message::from(format!("[用户插话] {text}")))));
        Some(out)
    }
}

impl AgentHook for ContextHook {
    /// 每次模型调用前选模型：`/model` 切过的标签在这时生效（路由在 build 时已注册）。
    fn on_model_select(&self, _ctx: &HookContext, _event: ModelSelection<'_>) -> ModelSelectionAction {
        match self.selected_label() {
            Some(label) => ModelSelectionAction::select(label),
            None => ModelSelectionAction::Continue,
        }
    }

    async fn on_completion_call(&self, _ctx: &HookContext, event: CompletionCallEvent<'_>) -> CompletionCallAction {
        let steered = self.steered(event.history);
        let preamble = self.patched_preamble();
        {
            let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            s.calls += 1;
            s.pending_at = Some(Instant::now());
        }
        if steered.is_none() && preamble.is_none() { return CompletionCallAction::Continue; }
        let mut patch = RequestPatch::new();
        if let Some(out) = steered { patch = patch.history(out); }
        if let Some(text) = preamble { patch = patch.preamble(text); }
        CompletionCallAction::Patch(patch)
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if let Some(resp) = event.completion() {
            let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = s.pending_at.take() {
                s.model_ms += at.elapsed().as_millis() as u64;
            }
            s.input_tokens += resp.usage.input_tokens.unwrap_or(0);
            s.output_tokens += resp.usage.output_tokens.unwrap_or(0);
            // 上下文长度只看最近一次调用；没报就沿用上一个值（不归零）。
            if let Some(n) = resp.usage.input_tokens { s.context_tokens = n; }
            return OutcomeAction::proceed();
        }
        if let Some(res) = event.tool_result() && res.is_success() {
            let text = res.output().render();
            if let Some(capped) = cap_tool_output(&text, crate::config::dir("cache", "cache").as_deref()) {
                return OutcomeAction::rewrite_tool_result(&event, capped);
            }
        }
        OutcomeAction::proceed()
    }

    async fn on_invalid_tool_call(&self, _ctx: &HookContext, event: &InvalidToolCallContext) -> Option<InvalidToolCallAction> {
        if !matches!(event.reason, InvalidToolCallReason::UnknownTool) { return None; }
        let stripped = event.tool_name.strip_prefix("mcp__").unwrap_or(&event.tool_name);
        if stripped != event.tool_name && event.available_tools.iter().any(|t| t == stripped) {
            return Some(InvalidToolCallAction::repair(stripped));
        }
        if let Some((server, _)) = stripped.split_once("__")
            && let Some(handle) = &self.tools
        {
            let servers = crate::mcp_servers();
            if let Some(cfg) = servers.get(server)
                && !handle.toolset().iter().any(|(n, _)| n.starts_with(&format!("{server}__")))
                && let Ok(names) = crate::expand_server(server, cfg, handle).await
                && !names.is_empty()
            {
                let has_target = names.iter().any(|n| n == stripped);
                let hint = if has_target {
                    format!("MCP server `{server}` 已自动加载，请直接调用 `{stripped}`（不带 `mcp__` 前缀）。")
                } else {
                    format!("MCP server `{server}` 已加载，但没有 `{stripped}`；可用工具：{}", names.join("、"))
                };
                return Some(InvalidToolCallAction::retry(hint));
            }
        }
        let same_prefix: Vec<&str> = stripped.split_once("__")
            .map(|(s, _)| event.available_tools.iter().filter(|t| t.starts_with(&format!("{s}__"))).map(String::as_str).collect())
            .unwrap_or_default();
        let list = if same_prefix.is_empty() {
            event.available_tools.iter().take(24).map(String::as_str).collect::<Vec<_>>().join("、")
        } else {
            same_prefix.join("、")
        };
        Some(InvalidToolCallAction::retry(format!("没有工具 `{}`（MCP 工具不带 `mcp__` 前缀）。当前可用：{}", event.tool_name, list)))
    }
}

/// 工具结果超过 [`TOOL_OUTPUT_MAX_CHARS`] 时整份落 `cache/tool-out/` 并只留头尾摘要 + 路径。
fn cap_tool_output(text: &str, cache_dir: Option<&std::path::Path>) -> Option<String> {
    let total = text.chars().count();
    if total <= TOOL_OUTPUT_MAX_CHARS { return None; }
    let head: String = text.chars().take(TOOL_OUTPUT_HEAD).collect();
    let tail: String = text.chars().skip(total - TOOL_OUTPUT_TAIL).collect();
    let saved = cache_dir.and_then(|dir| {
        let out_dir = dir.join("tool-out");
        std::fs::create_dir_all(&out_dir).ok()?;
        let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |a, b| (a ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        let path = out_dir.join(format!("out-{hash:016x}.txt"));
        std::fs::write(&path, text).ok()?;
        Some(path)
    });
    let note = match saved {
        Some(p) => format!("…（返回共 {total} 字，已截断；完整内容存 {}，需要细节用 read 按行看）", p.display()),
        None => format!("…（返回共 {total} 字，已截断）"),
    };
    Some(format!("{head}\n\n{note}\n\n{tail}"))
}

/// 图片换成占位符的副本；没有图片的消息返回 `None`，调用方继续共享原来的 `Arc`。
fn fold_images(msg: &Message) -> Option<Message> {
    let Message::User { content } = msg else { return None };
    if !content.iter().any(|part| matches!(part, UserContent::Image(_))) {
        return None;
    }
    let content = content
        .iter()
        .map(|part| match part {
            UserContent::Image(_) => UserContent::Text(Text::new("[Earlier image omitted]")),
            other => other.clone(),
        })
        .collect();
    Some(Message::User { content })
}

/// 每个用户轮交给 run 的完整历史：只把图片折成占位符，其余消息原样深拷贝进 `Arc`。
pub(crate) fn seed(history: &[Message]) -> Vec<Arc<Message>> {
    history.iter().map(|msg| Arc::new(fold_images(msg).unwrap_or_else(|| msg.clone()))).collect()
}

pub(crate) async fn run(agent: &Agent, user_msg: Message, history: Vec<Arc<Message>>, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let mut accumulated: Vec<Message> = Vec::new();
    let mut cur_user = user_msg;
    let mut cur_history = history.clone();

    for attempt in 0..=MAX_PROVIDER_RETRIES {
        let mut stream = agent.prompt(cur_user.clone()).history(cur_history.clone()).stream();
        let mut saw_output = false;
        let mut saw_tool = false;
        let mut step_text = String::new();
        let mut step_calls: Vec<ToolCall> = Vec::new();
        let mut step_results: Vec<ToolResult> = Vec::new();
        let mut retry_reason: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text, .. }))) => {
                    if !text.is_empty() {
                        saw_output = true;
                        step_text.push_str(&text);
                    }
                    let _ = tx.send(AgentMsg::TextDelta(text));
                }
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Reasoning { text, .. }))) => {
                    if !text.is_empty() {
                        let _ = tx.send(AgentMsg::ReasoningDelta(text));
                    }
                }
                Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                    saw_tool = true;
                    step_calls.push(tool_call.clone());
                    let _ = tx.send(AgentMsg::ToolStart(tool_call));
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                    step_results.push(tool_result.clone());
                    let _ = tx.send(AgentMsg::ToolDone(tool_result));
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let _ = tx.send(AgentMsg::Retried);
                }
                Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                    let output = resp.output();
                    let messages = if accumulated.is_empty() {
                        resp.messages
                    } else {
                        let mut all = accumulated;
                        all.push(cur_user);
                        all.extend(resp.messages);
                        all
                    };
                    let _ = tx.send(AgentMsg::Finished { output, messages });
                    return;
                }
                Ok(_) => {}
                Err(err) => {
                    let err_str = err.to_string();
                    if attempt < MAX_PROVIDER_RETRIES && is_retryable_provider_error(&err_str) {
                        retry_reason = Some(err_str);
                        break;
                    }
                    let _ = tx.send(AgentMsg::Failed(format_agent_err(&err)));
                    return;
                }
            }
        }
        if retry_reason.is_none() {
            let msg = "stream ended without final response";
            if attempt < MAX_PROVIDER_RETRIES {
                retry_reason = Some(msg.to_string());
            } else {
                let _ = tx.send(AgentMsg::Failed(msg.into()));
                return;
            }
        }
        if retry_reason.is_some() {
            if !saw_output && !saw_tool {
                let _ = tx.send(AgentMsg::Retried);
            } else {
                push_partial_progress(&mut accumulated, &cur_user, &step_text, &step_calls, &step_results);
                cur_history = history.iter().cloned().chain(accumulated.iter().cloned().map(Arc::new)).collect();
                cur_user = Message::user("[系统提示] 上一次模型响应在传输中意外中断，请紧接着上面的进度继续完成本轮，不要重复已经成功执行过的工具调用。");
                let _ = tx.send(AgentMsg::SegmentFlush);
            }
            tokio::time::sleep(std::time::Duration::from_millis(400 * (attempt as u64 + 1))).await;
        }
    }
}

/// 把中断前这一跳已经落地的进度收进 `accumulated`（只保留已配对 ToolDone 的调用，防止悬空 tool_call_id 触发 400）。
fn push_partial_progress(
    accumulated: &mut Vec<Message>,
    user_msg: &Message,
    step_text: &str,
    step_calls: &[ToolCall],
    step_results: &[ToolResult],
) {
    use rig_core::message::{AssistantContent, AssistantMessage};
    accumulated.push(user_msg.clone());
    let paired_calls: Vec<ToolCall> = step_calls
        .iter()
        .filter(|tc| step_results.iter().any(|r| r.call == tc.id))
        .cloned()
        .collect();
    let mut asst_parts = Vec::new();
    if !step_text.trim().is_empty() {
        asst_parts.push(AssistantContent::text(step_text));
    }
    for tc in paired_calls {
        asst_parts.push(AssistantContent::ToolCall(tc));
    }
    if !asst_parts.is_empty() {
        accumulated.push(Message::Assistant(AssistantMessage::new(asst_parts)));
    }
    if !step_results.is_empty() {
        let user_parts = step_results.iter().cloned().map(UserContent::ToolResult).collect();
        accumulated.push(Message::User { content: user_parts });
    }
}

fn is_retryable_provider_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "provider finish_reason: error",
        "stream ended without final response",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "502",
        "503",
        "504",
        "429",
        "too many requests",
        "timed out",
        "timeout",
        "connection reset",
        "connection closed",
        "apiconnectionerror",
        "openaiexception",
        "broken pipe",
        "unexpected eof",
        "error sending request",
        "incomplete message",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

/// 失败定稿：错误链展开＋落盘一条（落盘路径写进文本，供用户查日志）。
fn format_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> String {
    let mut out = format_err_chain(err);
    if let Some(path) = log_agent_err(err) {
        out.push_str(&format!(" | log: {}", path.display()));
    }
    out
}

/// 纯格式化：源链展开成 `outer | caused by: …`，无副作用（单测只验这一层）。
fn format_err_chain<E: std::error::Error + std::fmt::Debug>(err: &E) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !msg.is_empty() && parts.last().map(|s| s.as_str()) != Some(msg.as_str()) {
            parts.push(format!("caused by: {msg}"));
        }
        cur = src.source();
    }
    parts.join(" | ")
}

fn log_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> Option<PathBuf> {
    log_err_in(&crate::config::dir("logs", "logs")?, err)
}

/// 落盘到给定目录（运行期由 `config::dir("logs", "logs")` 给 `~/.rumi/logs`，可用 `paths.logs` 改；单测给临时目录，不碰真 HOME）。
fn log_err_in<E: std::error::Error + std::fmt::Debug>(dir: &std::path::Path, err: &E) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join("error.log");
    let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok()?;
    writeln!(fh, "[{}] {}\n{:#?}\n---", chrono_free_timestamp(), err, err).ok()?;
    Some(path)
}

fn chrono_free_timestamp() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{DocumentSourceKind, Image, ImageMediaType};

    #[derive(Debug)]
    struct DummyErr {
        msg: &'static str,
        src: Option<Box<DummyErr>>,
    }
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.msg)
        }
    }
    impl std::error::Error for DummyErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.src.as_deref().map(|e| e as _)
        }
    }

    #[test]
    fn fold_images_replaces_only_images() {
        let img = Message::User {
            content: vec![
                UserContent::Text(Text::new("look at this")),
                UserContent::Image(Image { data: DocumentSourceKind::Raw(vec![1, 2, 3, 4]), media_type: Some(ImageMediaType::PNG), ..Default::default() }),
            ],
        };
        let folded = fold_images(&img).expect("image message folds");
        match &folded {
            Message::User { content } => {
                assert_eq!(content.len(), 2);
                assert!(matches!(&content[0], UserContent::Text(t) if t.text == "look at this"));
                assert!(matches!(&content[1], UserContent::Text(t) if t.text == "[Earlier image omitted]"));
            }
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(fold_images(&Message::user("no image")).is_none());
    }

    fn user_text(msg: &Arc<Message>) -> String {
        match msg.as_ref() {
            Message::User { content } => content.iter().filter_map(UserContent::as_text).collect::<Vec<_>>().join(""),
            other => panic!("not a user message: {other:?}"),
        }
    }

    #[test]
    fn seed_keeps_every_message_and_folds_images() {
        let history = vec![Message::user("一"), Message::assistant("y".repeat(100_000)), Message::user("二")];
        let seeded = seed(&history);
        assert_eq!(seeded.len(), 3, "历史不裁剪也不丢弃");
        assert_eq!(user_text(&seeded[0]), "一");
        assert_eq!(user_text(&seeded[2]), "二");
    }

    #[test]
    fn steered_appends_pending_and_leaves_history_alone() {
        let steer: SteerQueue = Arc::new(Mutex::new(vec!["换个话题".into()]));
        let hook = ContextHook::new(steer, StatsHandle::default(), "基础 preamble".into());
        let history = vec![Arc::new(Message::user("hi"))];
        let out = hook.steered(&history).expect("pending steer is appended");
        assert_eq!(out.len(), 2);
        assert_eq!(user_text(&out[0]), "hi");
        assert_eq!(user_text(&out[1]), "[用户插话] 换个话题");
        assert!(hook.steered(&history).is_none(), "队列已空，请求原样发出");
    }

    #[test]
    fn selected_label_follows_the_shared_slot_and_clears_when_empty() {
        let slot: crate::models::CurrentModel = std::sync::Arc::new(Mutex::new("qwenwork-enterprise/deepseek-flash".into()));
        let hook = ContextHook::new(SteerQueue::default(), StatsHandle::default(), "p".into());
        assert_eq!(hook.selected_label(), None, "没接槽就不发选择，沿用默认模型");
        let hook = hook.with_model(slot.clone());
        assert_eq!(hook.selected_label().as_deref(), Some("qwenwork-enterprise/deepseek-flash"));
        *slot.lock().unwrap() = "copilot/gpt-5.3-codex".into();
        assert_eq!(hook.selected_label().as_deref(), Some("copilot/gpt-5.3-codex"), "/model 改完下一轮就读到新标签");
        *slot.lock().unwrap() = "  ".into();
        assert_eq!(hook.selected_label(), None, "空标签回落默认模型，不把空名字当路由");
    }

    #[test]
    fn patched_preamble_appends_loaded_server_instructions() {
        let hook = ContextHook::new(SteerQueue::default(), StatsHandle::default(), "基础 preamble".into());
        crate::remember_instructions("hooktest", Some("派单前先读 §6"));
        let text = hook.patched_preamble().expect("有 server 说明就发 preamble patch");
        assert!(text.starts_with("基础 preamble"), "基础 preamble 保留在前：{text}");
        assert!(text.contains("### hooktest\n派单前先读 §6"), "说明拼在后面：{text}");
    }

    #[test]
    fn redact_home_masks_username_prefix() {
        let text = "工作目录：/Users/someone/Documents/x\n见 /Users/someone/.rumi/executors/aide/duty.md";
        assert_eq!(
            redact_home(text, Some("/Users/someone/")),
            "工作目录：~/Documents/x\n见 ~/.rumi/executors/aide/duty.md",
            "家目录前缀（含末尾斜杠）换成 ~，用户名不留在提示词里"
        );
        assert_eq!(redact_home("无路径", Some("/Users/someone")), "无路径", "不含家目录前缀原样返回");
        assert_eq!(redact_home("/Users/someone/x", None), "/Users/someone/x", "拿不到 HOME 时不改");
    }

    #[test]
    fn retryable_provider_error_matches_finish_reason_error() {
        assert!(is_retryable_provider_error(
            "ResponseError: the provider failed the turn without an answer: Provider finish_reason: error"
        ));
        assert!(is_retryable_provider_error("stream ended without final response"));
        assert!(is_retryable_provider_error("HTTP 502 Bad Gateway"));
        assert!(is_retryable_provider_error("connection reset by peer"));
        assert!(is_retryable_provider_error("request timed out"));
        assert!(is_retryable_provider_error(
            r#"ProviderResponseError: {"error": {"message": "litellm.APIConnectionError: APIConnectionError: OpenAIException - ", "type": null, "param": null, "code": "500"}}"#
        ));
        assert!(!is_retryable_provider_error("401 Unauthorized"));
    }

    #[test]
    fn push_partial_progress_keeps_paired_tools_and_drops_dangling_calls() {
        use rig_core::message::{AssistantContent, CallId, ToolFunction, ToolName};
        let mut acc = Vec::new();
        let done_id = CallId::from_wire("c1");
        let dangling_id = CallId::from_wire("c2");
        let calls = vec![
            ToolCall {
                id: done_id.clone(),
                function: ToolFunction { name: ToolName::new("read").unwrap(), arguments: Default::default(), invalid_arguments: None },
                native: None,
            },
            ToolCall {
                id: dangling_id,
                function: ToolFunction { name: ToolName::new("shell").unwrap(), arguments: Default::default(), invalid_arguments: None },
                native: None,
            },
        ];
        let results = vec![ToolResult {
            call: done_id.clone(),
            name: ToolName::new("read").unwrap(),
            content: vec![rig_core::message::ToolResultContent::Text(Text::new("ok"))],
            is_error: false,
        }];
        push_partial_progress(&mut acc, &Message::user("查一下"), "我先看下", &calls, &results);
        assert_eq!(acc.len(), 3, "user + assistant(text + c1) + user(r1)");
        let Message::Assistant(a) = &acc[1] else { panic!("expected assistant") };
        assert_eq!(a.content.len(), 2, "只保留文本和已配对的 c1，丢掉悬空的 c2");
        assert!(matches!(&a.content[1], AssistantContent::ToolCall(tc) if tc.id == done_id));
    }

    #[test]
    fn format_agent_err_expands_source_chain() {
        let err = DummyErr { msg: "outer", src: Some(Box::new(DummyErr { msg: "inner root cause", src: None })) };
        let text = format_err_chain(&err);
        assert!(text.contains("outer"));
        assert!(text.contains("caused by: inner root cause"));
    }

    #[test]
    fn log_err_in_writes_only_to_given_dir() {
        let dir = std::env::temp_dir().join(format!("rumi-errlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = dir.join("logs");
        let err = DummyErr { msg: "outer", src: None };
        let path = log_err_in(&logs, &err).expect("临时目录里能落盘");
        assert_eq!(path, logs.join("error.log"));
        log_err_in(&logs, &err).expect("再落一条追加");
        let body = std::fs::read_to_string(&path).expect("读到日志");
        assert_eq!(body.matches("\n---").count(), 2, "两次调用追加两条：{body}");
        assert!(body.contains("outer"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cap_tool_output_saves_large_text_and_keeps_head_tail() {
        assert!(cap_tool_output("short", None).is_none());
        let dir = std::env::temp_dir().join(format!("rumi-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let big = format!("HEAD-{}-TAIL", "字".repeat(TOOL_OUTPUT_MAX_CHARS + 500));
        let out = cap_tool_output(&big, Some(&dir)).expect("超限必须截断");
        assert!(out.starts_with("HEAD-"));
        assert!(out.ends_with("-TAIL"));
        assert!(out.contains("tool-out/out-"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
