//! Shared Rig turn streaming for TUI and headless execution.

use std::sync::{Arc, Mutex};
use std::{io::Write, path::PathBuf};

use futures::StreamExt;
use rig::memory::HeuristicTokenCounter;
use rig_agent::agent::{
    Agent, AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, MultiTurnStreamItem, OutcomeAction, OutcomeEvent, RequestPatch,
};
use rig_core::conversation::pairing::safe_start;
use rig_core::message::{Message, Text, ToolCall, ToolResult, UserContent};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;

pub(crate) enum AgentMsg {
    TextDelta(String),
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    Finished { output: String, messages: Vec<Message> },
    Failed(String),
    UpdateDone(Result<String, String>),
    BrowserOpenFailed(String),
}

const MAX_PROVIDER_RETRIES: usize = 2;

/// 一轮生成中间插的话，由 [`ContextHook`] 在下一次模型调用前追到历史尾部。
pub(crate) type SteerQueue = Arc<Mutex<Vec<String>>>;

/// 触发裁剪后一次收到预算的这个比例：请求前缀在后续若干次调用里保持不变，provider 的 prompt cache 才能命中。
const KEEP_RATIO: f64 = 0.55;
const DEFAULT_BUDGET: usize = 32_000;
/// 旧轮被压掉后留下的那行提示的开头，用来认出并替换旧的同一条。
const TRIM_NOTE: &str = "[更早的对话已压缩";

fn budget() -> usize {
    std::env::var("RUMI_CONTEXT_TOKENS").ok().and_then(|s| s.parse().ok()).filter(|n| *n > 0).unwrap_or(DEFAULT_BUDGET)
}

/// provider 自己报的 token 数（`usage.input_tokens`）相对我们估算的比例。它一并吸收中文按字节低估、preamble
/// 与工具定义这些固定开销，换模型、加载新 MCP server 都能自适应。
struct ContextState {
    scale: f64,
    /// 本次 run 里窗口的起点，只增不减，下一次 run 开头归零。
    start: usize,
    sent: usize,
}

/// 每次模型调用前把历史收进预算：只留尾部，触发时一次收到 [`KEEP_RATIO`]，顺手甩掉排队中的插话。
pub(crate) struct ContextHook {
    steer: SteerQueue,
    state: Mutex<ContextState>,
}

impl ContextHook {
    pub(crate) fn new(steer: SteerQueue) -> Self {
        Self { steer, state: Mutex::new(ContextState { scale: 1.0, start: 0, sent: 0 }) }
    }
}

fn tokens(counter: &HeuristicTokenCounter, scale: f64, msg: &Message) -> usize {
    (counter.count(msg) as f64 * scale).ceil() as usize
}

/// 从最新一条往回累加，返回仍装得下 `budget` 的最老下标与它们的总量：最新那条无论多大都留着。
fn tail_start(len: usize, budget: usize, mut cost: impl FnMut(usize) -> usize) -> (usize, usize) {
    let (mut acc, mut at) = (0usize, len);
    for i in (0..len).rev() {
        let c = cost(i);
        if acc + c > budget && at < len {
            break;
        }
        acc += c;
        at = i;
    }
    (at, acc)
}

/// 窗口的起点与它占的 token：装得下就不动（前缀稳定），装不下就一次收到预算的 [`KEEP_RATIO`]；
/// 复杂度 O(窗口)，返回的都是 `Arc` 引用计数，不深拷贝消息。
fn window(history: &[Arc<Message>], budget: usize, scale: f64, start: usize) -> (usize, usize) {
    let counter = HeuristicTokenCounter::default();
    let cost = |i: usize| tokens(&counter, scale, &history[i]);
    let start = start.min(history.len());
    let kept: usize = (start..history.len()).map(|i| cost(i)).sum();
    if kept <= budget {
        return (start, kept);
    }
    let (at, acc) = tail_start(history.len(), (budget as f64 * KEEP_RATIO) as usize, cost);
    (safe_start(history, at), acc)
}

impl AgentHook for ContextHook {
    async fn on_completion_call(&self, _ctx: &HookContext, event: CompletionCallEvent<'_>) -> CompletionCallAction {
        let pending: Vec<String> = self.steer.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if event.turn == 1 {
            state.start = 0;
        }
        let (scale, budget) = (state.scale, budget());
        let (start, kept) = window(event.history, budget, scale, state.start);
        state.start = start;
        if start == 0 && pending.is_empty() {
            state.sent = kept;
            return CompletionCallAction::Continue;
        }
        let mut out: Vec<Arc<Message>> = event.history[start..].to_vec();
        for text in pending {
            out.push(Arc::new(Message::from(format!("[用户插话] {text}"))));
        }
        let counter = HeuristicTokenCounter::default();
        state.sent = out.iter().map(|msg| tokens(&counter, scale, msg)).sum();
        CompletionCallAction::Patch(RequestPatch::new().history(out))
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let actual = event.completion().and_then(|resp| resp.usage.input_tokens).filter(|n| *n > 0);
        if let Some(actual) = actual {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.sent > 0 {
                let fitted = state.scale * actual as f64 / state.sent as f64;
                state.scale = (state.scale * 0.7 + fitted * 0.3).clamp(0.5, 8.0);
            }
        }
        OutcomeAction::proceed()
    }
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

fn is_trim_note(msg: &Message) -> bool {
    matches!(msg, Message::User { content }
        if matches!(content.first(), Some(UserContent::Text(text)) if text.text.starts_with(TRIM_NOTE)))
}

/// 每个用户轮交给 run 的尾部历史：只深拷贝窗口内的消息（图在落盘时已折叠，这里兜住旧文件）。
pub(crate) fn seed(history: &[Message]) -> Vec<Arc<Message>> {
    let counter = HeuristicTokenCounter::default();
    let (at, _) = tail_start(history.len(), budget(), |i| counter.count(&history[i]));
    history[at..].iter().map(|msg| Arc::new(fold_images(msg).unwrap_or_else(|| msg.clone()))).collect()
}

/// 存盘的对话历史超过两倍预算就丢掉最老的若干轮、留一行提示：会话常年不换，靠这里收住文件大小和每轮写盘开销。
pub(crate) fn compact_stored(history: &mut Vec<Message>) {
    let counter = HeuristicTokenCounter::default();
    if history.iter().map(|msg| counter.count(msg)).sum::<usize>() <= budget() * 2 {
        return;
    }
    let (at, _) = tail_start(history.len(), budget(), |i| counter.count(&history[i]));
    let skip_note = usize::from(history.first().is_some_and(is_trim_note));
    let at = safe_start(history, at).max(skip_note);
    let dropped = history.len() - at;
    history.drain(..at);
    history.insert(0, Message::from(format!("{TRIM_NOTE}（{dropped} 条）；更早的结论在 ~/.rumi/notes，需要时重新读取或执行]")));
}

pub(crate) async fn run(agent: &Agent, user_msg: Message, history: Vec<Arc<Message>>, tx: &mpsc::UnboundedSender<AgentMsg>) {
    for attempt in 0..=MAX_PROVIDER_RETRIES {
        let mut stream = agent.prompt(user_msg.clone()).history(history.clone()).stream();
        let mut saw_output = false;
        let mut saw_tool = false;
        let mut retry_reason: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text, .. }))) => {
                    if !text.is_empty() {
                        saw_output = true;
                    }
                    let _ = tx.send(AgentMsg::TextDelta(text));
                }
                Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                    saw_tool = true;
                    let _ = tx.send(AgentMsg::ToolStart(tool_call));
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                    let _ = tx.send(AgentMsg::ToolDone(tool_result));
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let _ = tx.send(AgentMsg::Retried);
                }
                Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                    let output = resp.output();
                    let _ = tx.send(AgentMsg::Finished { output, messages: resp.messages });
                    return;
                }
                Ok(_) => {}
                Err(err) => {
                    let err_str = err.to_string();
                    if attempt < MAX_PROVIDER_RETRIES && !saw_output && !saw_tool && is_retryable_provider_error(&err_str) {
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
            if attempt < MAX_PROVIDER_RETRIES && !saw_output && !saw_tool {
                retry_reason = Some(msg.to_string());
            } else {
                let _ = tx.send(AgentMsg::Failed(msg.into()));
                return;
            }
        }
        if retry_reason.is_some() {
            let _ = tx.send(AgentMsg::Retried);
            tokio::time::sleep(std::time::Duration::from_millis(400 * (attempt as u64 + 1))).await;
        }
    }
}

fn is_retryable_provider_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("provider finish_reason: error") || lower.contains("stream ended without final response")
}

fn format_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !msg.is_empty() && parts.last().map(|s| s.as_str()) != Some(msg.as_str()) {
            parts.push(format!("caused by: {msg}"));
        }
        cur = src.source();
    }
    let log_path = log_agent_err(err);
    let mut out = parts.join(" | ");
    if let Some(path) = log_path {
        out.push_str(&format!(" | log: {}", path.display()));
    }
    out
}

fn log_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join(".rumi").join("logs");
    std::fs::create_dir_all(&dir).ok()?;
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

    fn arcs(messages: Vec<Message>) -> Vec<Arc<Message>> {
        messages.into_iter().map(Arc::new).collect()
    }

    /// 约 4 字节/token 的纯文本消息，方便算预算。
    fn filler(chars: usize) -> Message {
        Message::user("x".repeat(chars))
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

    /// 约 10004 token 的消息：三条就超过默认的 32000 预算。
    fn big() -> Message {
        filler(40_000)
    }

    #[test]
    fn window_hits_budget_then_keeps_its_prefix() {
        // 每条 404 token，三条共 1212。
        let history = arcs(vec![filler(1_600), filler(1_600), filler(1_600)]);
        let (start, kept) = window(&history, 1_300, 1.0, 0);
        assert_eq!(start, 0, "fits: nothing is trimmed");
        assert!((1_200..1_300).contains(&kept), "kept = {kept}");

        let (start, _) = window(&history, 1_200, 1.0, 0);
        assert_eq!(start, 2, "over budget: whole messages go from the front");

        let (start, _) = window(&history, 1_200, 1.0, 2);
        assert_eq!(start, 2, "a window that still fits stays put so the prefix keeps hitting the cache");
    }

    #[test]
    fn window_keeps_the_newest_message_however_big() {
        let history = arcs(vec![filler(1_600), big()]);
        let (start, _) = window(&history, 1_300, 1.0, 0);
        assert_eq!(start, 1, "the oversized newest message is kept, older ones go");
    }

    #[test]
    fn window_follows_the_fitted_scale() {
        let history = arcs(vec![filler(1_600), filler(1_600), filler(1_600)]);
        assert_eq!(window(&history, 1_300, 1.0, 0).0, 0);
        assert_eq!(window(&history, 1_300, 3.0, 0).0, 2, "a 3x ratio trims what used to fit");
    }

    #[test]
    fn seed_takes_only_the_budgeted_tail() {
        let history: Vec<Message> = (0..5).map(|_| big()).collect();
        let seeded = seed(&history);
        assert!(seeded.len() < history.len(), "seed = {} of {}", seeded.len(), history.len());
        assert!(seeded.len() >= 2, "newest messages are kept");
    }

    #[test]
    fn compact_stored_drops_old_turns_and_leaves_one_note() {
        let mut history: Vec<Message> = (0..6).flat_map(|_| [big(), Message::assistant("x".repeat(40_000))]).collect();
        history.push(Message::user("last"));
        let before = history.len();
        compact_stored(&mut history);
        let after = history.len();
        assert!(after < before, "{before} -> {after}");
        assert!(history.first().is_some_and(is_trim_note), "old turns become one note: {:?}", history.first());
        assert!(history.last().is_some_and(|msg| matches!(msg, Message::User { .. })));
        history.push(big());
        history.push(big());
        compact_stored(&mut history);
        assert_eq!(history.iter().filter(|msg| is_trim_note(msg)).count(), 1, "the old note is replaced, not stacked");
    }

    #[test]
    fn compact_stored_leaves_small_histories_alone() {
        let mut history = vec![Message::user("hi"), Message::assistant("hello")];
        compact_stored(&mut history);
        assert_eq!(history.len(), 2);
        assert!(matches!(history.first(), Some(Message::User { content })
            if matches!(content.first(), Some(UserContent::Text(t)) if t.text == "hi")));
    }

    #[test]
    fn retryable_provider_error_matches_finish_reason_error() {
        assert!(is_retryable_provider_error(
            "ResponseError: the provider failed the turn without an answer: Provider finish_reason: error"
        ));
        assert!(is_retryable_provider_error("stream ended without final response"));
        assert!(!is_retryable_provider_error("401 Unauthorized"));
    }

    #[test]
    fn format_agent_err_expands_source_chain() {
        let err = DummyErr { msg: "outer", src: Some(Box::new(DummyErr { msg: "inner root cause", src: None })) };
        let text = format_agent_err(&err);
        assert!(text.contains("outer"));
        assert!(text.contains("caused by: inner root cause"));
    }
}
