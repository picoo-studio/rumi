//! Shared Rig turn streaming for TUI and headless execution.

use std::borrow::Borrow;
use std::sync::{Arc, Mutex};
use std::{io::Write, path::PathBuf, time::Instant};

use futures::StreamExt;
use rig::memory::HeuristicTokenCounter;
use rig_agent::agent::{
    Agent, AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, MultiTurnStreamItem, OutcomeAction, OutcomeEvent, RequestPatch,
};
use rig_core::conversation::pairing::safe_start;
use rig_core::message::{AssistantContent, Message, Text, ToolCall, ToolResult, ToolResultContent, UserContent};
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

/// 一次 run 的机器可读统计（`run --trace` 落盘就是它）：模型调用数/耗时、上下文前缀、provider 实报 token。
/// 每次模型调用必定先经 [`ContextHook`]，故在 hook 里累加，不在流式事件里重复计数。
#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) calls: usize,
    pub(crate) model_ms: u64,
    pub(crate) clipped_calls: usize,
    /// 最近一次提交给模型的历史估算（不含 preamble 与工具定义）。
    pub(crate) prefix_tokens: usize,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    /// 上一次模型调用的开始时刻，用来算 `model_ms`。
    pub(crate) pending_at: Option<Instant>,
}

pub(crate) type StatsHandle = Arc<Mutex<Stats>>;

/// 触发裁剪后一次收到预算的这个比例：请求前缀在后续若干次调用里保持不变，provider 的 prompt cache 才能命中。
const KEEP_RATIO: f64 = 0.55;
/// 历史预算，按估算 token 计。96k 看着宽安全，但每轮 prefill 就得多算这么多 token：实测每多 1k 输入
/// 约多 26µs/次调用（53k 前缀 2.3s/次 vs 4k 前缀 1.0s/次），所以默认砍到 24k，代价是老细节忘得快。
/// 要在同一二进制上 A/B，用 `RUMI_CONTEXT_TOKENS=96000` 跑回旧值。
const DEFAULT_BUDGET: usize = 128_000;
/// 旧轮被压掉后留下的那行提示的开头，用来认出并替换旧的同一条。
const TRIM_NOTE: &str = "[更早的对话已压缩";
/// 助手的旧长回复削到这个字数：它最可再生，先拿它换地方。
const ASSISTANT_HEAD: usize = 4000;
/// 旧工具输出再削时留的头部字数：够认出「跑了什么、看到哪段」，细节让模型重跑。
const TOOL_HEAD: usize = 10_500;

fn budget() -> usize {
    std::env::var("RUMI_CONTEXT_TOKENS").ok().and_then(|s| s.parse().ok()).filter(|n| *n > 0).unwrap_or(DEFAULT_BUDGET)
}

/// provider 自己报的 token 数（`usage.input_tokens`）相对我们估算的比例。它一并吸收中文按字节低估、preamble
/// 与工具定义这些固定开销，换模型、加载新 MCP server 都能自适应。
struct ContextState {
    scale: f64,
    /// 本次 run 里窗口的起点，只增不减，下一次 run 开头归零。
    start: usize,
    /// 本次 run 是否已经在削旧内容；一旦削过就一直削，前缀才不在预算边上抖。下一次 run 开头归零。
    clipped: bool,
    sent: usize,
}

/// 每次模型调用前把历史收进预算：只留尾部，触发时一次收到 [`KEEP_RATIO`]，顺手甩掉排队中的插话。
pub(crate) struct ContextHook {
    steer: SteerQueue,
    state: Mutex<ContextState>,
    stats: StatsHandle,
}

impl ContextHook {
    pub(crate) fn new(steer: SteerQueue, stats: StatsHandle) -> Self {
        Self { steer, state: Mutex::new(ContextState { scale: 1.0, start: 0, clipped: false, sent: 0 }), stats }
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

/// 超预算后的第二道压缩（第一道是整轮砍掉）：只留开头 `cap` 个字并注明截掉多少，本来就短的返回 `None`。
fn clip(text: &str, cap: usize) -> Option<String> {
    let over = text.chars().count().checked_sub(cap)?;
    let head: String = text.chars().take(cap).collect();
    Some(format!("{head}…[已截断 {over} 字]"))
}

/// 助手的旧长回复：文本块削到 [`ASSISTANT_HEAD`]，工具调用与推理块原样保留（它们要和结果成对回给 provider）。
fn clip_assistant(msg: &Message) -> Option<Message> {
    let Message::Assistant(turn) = msg else { return None };
    let mut hit = false;
    let content = turn
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => match clip(&text.text, ASSISTANT_HEAD) {
                Some(short) => {
                    hit = true;
                    AssistantContent::Text(Text::new(short))
                }
                None => block.clone(),
            },
            other => other.clone(),
        })
        .collect();
    hit.then(|| Message::Assistant(turn.clone().with_content(content)))
}

/// 旧工具输出：手写的文字削到 [`TOOL_HEAD`]，call id、工具名、错误标记和 JSON 原样保留。
fn clip_tool_result(msg: &Message) -> Option<Message> {
    let Message::User { content } = msg else { return None };
    let mut hit = false;
    let content = content
        .iter()
        .map(|part| match part {
            UserContent::ToolResult(result) => {
                let trimmed = result
                    .content
                    .iter()
                    .map(|item| match item {
                        ToolResultContent::Text(text) => match clip(&text.text, TOOL_HEAD) {
                            Some(short) => {
                                hit = true;
                                ToolResultContent::Text(Text::new(short))
                            }
                            None => item.clone(),
                        },
                        other => other.clone(),
                    })
                    .collect();
                UserContent::ToolResult(ToolResult { content: trimmed, ..result.clone() })
            }
            other => other.clone(),
        })
        .collect();
    hit.then_some(Message::User { content })
}

/// 当前这一轮的起点：最后一条带文字的用户提问。它和之后的工具往返都是模型眼前的东西，一个字不削。
fn turn_start<M: Borrow<Message>>(history: &[M]) -> usize {
    history
        .iter()
        .rposition(|msg| {
            matches!(msg.borrow(), Message::User { content }
            if content.iter().any(|part| matches!(part, UserContent::Text(_))))
        })
        .unwrap_or_else(|| history.len().saturating_sub(1))
}

/// 把 `history[..upto]` 逐条削一遍，返回等长的替身表：`None` 表示这条不动，用原样那条。
fn clip_older<M: Borrow<Message>>(history: &[M], upto: usize) -> Vec<Option<Message>> {
    history
        .iter()
        .enumerate()
        .map(|(i, msg)| if i < upto { clip_assistant(msg.borrow()).or_else(|| clip_tool_result(msg.borrow())) } else { None })
        .collect()
}

/// 一次模型调用真正发出去的那串历史。
struct Fitted {
    start: usize,
    kept: usize,
    out: Vec<Arc<Message>>,
    /// 这次削过东西：调用方据此记住「本 run 从此一直削」，前缀才稳定。
    clipped: bool,
}

/// 把历史收进预算：先看窗口装不装得下（前缀不动就缓存命中），装不下再削旧内容（[`clip_older`]），
/// 削完还不够才从最老处整轮砍到预算的 [`KEEP_RATIO`]；用户原话只会整条被砍，不会被截字。
/// 复杂度 O(窗口)，只对削过的消息深拷贝。
fn fit(history: &[Arc<Message>], budget: usize, scale: f64, start: usize, clip: bool) -> Fitted {
    let counter = HeuristicTokenCounter::default();
    let len = history.len();
    let from = start.min(len);
    let cost = |stand_ins: &[Option<Message>], i: usize| match stand_ins.get(i).and_then(Option::as_ref) {
        Some(msg) => tokens(&counter, scale, msg),
        None => tokens(&counter, scale, &history[i]),
    };
    let total = |stand_ins: &[Option<Message>], from: usize| (from..len).map(|i| cost(stand_ins, i)).sum::<usize>();
    let mut stand_ins = if clip { clip_older(history, turn_start(history)) } else { Vec::new() };
    let mut kept = total(&stand_ins, from);
    if kept > budget && stand_ins.is_empty() {
        stand_ins = clip_older(history, turn_start(history));
        kept = total(&stand_ins, from);
    }
    let mut start = from;
    if kept > budget {
        let (at, _) = tail_start(len, (budget as f64 * KEEP_RATIO) as usize, |i| cost(&stand_ins, i));
        start = safe_start(history, at);
        kept = total(&stand_ins, start);
    }
    let out = (start..len)
        .map(|i| match stand_ins.get(i).and_then(Option::as_ref) {
            Some(msg) => Arc::new(msg.clone()),
            None => history[i].clone(),
        })
        .collect();
    Fitted { start, kept, out, clipped: stand_ins.iter().any(Option::is_some) }
}

impl AgentHook for ContextHook {
    async fn on_completion_call(&self, _ctx: &HookContext, event: CompletionCallEvent<'_>) -> CompletionCallAction {
        let pending: Vec<String> = self.steer.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if event.turn == 1 {
            state.start = 0;
            state.clipped = false;
        }
        let fitted = fit(event.history, budget(), state.scale, state.start, state.clipped);
        (state.start, state.clipped) = (fitted.start, fitted.clipped);
        let patch = if fitted.start == 0 && !fitted.clipped && pending.is_empty() {
            state.sent = fitted.kept;
            None
        } else {
            let mut out = fitted.out;
            for text in pending {
                out.push(Arc::new(Message::from(format!("[用户插话] {text}"))));
            }
            let counter = HeuristicTokenCounter::default();
            let scale = state.scale;
            state.sent = out.iter().map(|msg| tokens(&counter, scale, msg)).sum();
            Some(out)
        };
        {
            let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            s.calls += 1;
            s.prefix_tokens = state.sent;
            s.clipped_calls += usize::from(state.clipped);
            s.pending_at = Some(Instant::now());
        }
        match patch {
            Some(out) => CompletionCallAction::Patch(RequestPatch::new().history(out)),
            None => CompletionCallAction::Continue,
        }
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let Some(resp) = event.completion() else { return OutcomeAction::proceed() };
        {
            let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = s.pending_at.take() {
                s.model_ms += at.elapsed().as_millis() as u64;
            }
            s.input_tokens += resp.usage.input_tokens.unwrap_or(0);
            s.output_tokens += resp.usage.output_tokens.unwrap_or(0);
        }
        if let Some(actual) = resp.usage.input_tokens.filter(|n| *n > 0) {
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

/// 每个用户轮交给 run 的尾部历史：先削旧内容再多留几轮，只深拷贝留下的消息（图在落盘时已折叠，这里兜住旧文件）。
pub(crate) fn seed(history: &[Message]) -> Vec<Arc<Message>> {
    let counter = HeuristicTokenCounter::default();
    let stand_ins = clip_older(history, turn_start(history));
    let msg_at = |i: usize| stand_ins.get(i).and_then(Option::as_ref).unwrap_or(&history[i]);
    let (at, _) = tail_start(history.len(), budget(), |i| counter.count(msg_at(i)));
    (at..history.len()).map(|i| Arc::new(fold_images(msg_at(i)).unwrap_or_else(|| msg_at(i).clone()))).collect()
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
    use rig_core::message::{CallId, DocumentSourceKind, Image, ImageMediaType, ToolName};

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

    /// 约预算三分之一的消息：几条就超过预算。
    fn big() -> Message {
        filler(budget() * 5 / 4)
    }

    /// 只有整轮砍的逻辑：`clip = false` 时 `fit` 就是原来那个窗口，装不下就整条整条从前面砍。
    #[test]
    fn fit_hits_budget_then_keeps_its_prefix() {
        // 每条 404 token，三条共 1212。
        let history = arcs(vec![filler(1_600), filler(1_600), filler(1_600)]);
        let fitted = fit(&history, 1_300, 1.0, 0, false);
        assert_eq!(fitted.start, 0, "fits: nothing is trimmed");
        assert!((1_200..1_300).contains(&fitted.kept), "kept = {}", fitted.kept);
        assert_eq!(fitted.out.len(), 3, "拍出去的还是那三条原样消息");

        let fitted = fit(&history, 1_200, 1.0, 0, false);
        assert_eq!(fitted.start, 2, "over budget: whole messages go from the front");
        assert_eq!(fitted.out.len(), 1, "用户原话整条砍，不截字");

        assert_eq!(fit(&history, 1_200, 1.0, 2, false).start, 2, "a window that still fits stays put so the prefix keeps hitting the cache");
    }

    #[test]
    fn fit_keeps_the_newest_message_however_big() {
        let history = arcs(vec![filler(1_600), big()]);
        assert_eq!(fit(&history, 1_300, 1.0, 0, false).start, 1, "the oversized newest message is kept, older ones go");
    }

    #[test]
    fn fit_follows_the_fitted_scale() {
        let history = arcs(vec![filler(1_600), filler(1_600), filler(1_600)]);
        assert_eq!(fit(&history, 1_300, 1.0, 0, false).start, 0);
        assert_eq!(fit(&history, 1_300, 3.0, 0, false).start, 2, "a 3x ratio trims what used to fit");
    }

    /// 旧助手长回复与旧工具输出先被截字，截完装得下就不砍轮次，用户原话一字不少。
    #[test]
    fn fit_clips_old_prose_and_tool_output_before_cutting_turns() {
        let history = arcs(vec![
            Message::user("问：看看日志"),
            Message::assistant("y".repeat(4_000)),
            Message::tool_result(CallId::from_wire("c1"), ToolName::new("shell").unwrap(), "z".repeat(6_000)),
            Message::user("那再看看另一个"),
        ]);
        let counter = HeuristicTokenCounter::default();
        let raw: usize = history.iter().map(|msg| counter.count(msg)).sum();
        let budget = raw * 6 / 10;

        let fitted = fit(&history, budget, 1.0, 0, true);
        assert!(fitted.clipped);
        assert_eq!(fitted.start, 0, "削完就装得下：不砍轮次");
        assert!(fitted.kept <= budget, "kept = {} budget = {budget}", fitted.kept);

        let assistant = assistant_text(&fitted.out[1]);
        assert!(assistant.starts_with(&"y".repeat(ASSISTANT_HEAD)), "开了头");
        assert!(assistant.ends_with("…[已截断 3600 字]"), "标注截了多少: {assistant}");

        let tool = tool_text(&fitted.out[2]);
        assert!(tool.ends_with(&format!("…[已截断 {} 字]", 6_000 - TOOL_HEAD)), "{tool}");

        assert_eq!(user_text(&fitted.out[0]), "问：看看日志", "用户原话不动");
        assert_eq!(user_text(&fitted.out[3]), "那再看看另一个", "当前这一轮不动");
    }

    /// 当前这一轮（最后一条用户提问之后）是模型眼前的东西，多长都不削。
    #[test]
    fn fit_leaves_the_running_turn_alone() {
        let history = arcs(vec![Message::user("hi"), Message::user("再来"), Message::assistant("y".repeat(4_000))]);
        let fitted = fit(&history, 10_000, 1.0, 0, true);
        assert!(!fitted.clipped, "只有当前这一轮，没东西可削");
        assert_eq!(assistant_text(&fitted.out[2]).chars().count(), 4_000);
    }

    fn assistant_text(msg: &Arc<Message>) -> String {
        match msg.as_ref() {
            Message::Assistant(turn) => turn.content.iter().filter_map(AssistantContent::as_text).collect::<Vec<_>>().join(""),
            other => panic!("not an assistant message: {other:?}"),
        }
    }

    fn tool_text(msg: &Arc<Message>) -> String {
        match msg.as_ref() {
            Message::User { content } => content
                .iter()
                .find_map(UserContent::as_tool_result)
                .and_then(|result| result.content.iter().find_map(ToolResultContent::as_text).map(str::to_owned))
                .unwrap_or_else(|| panic!("not a tool result: {msg:?}")),
            other => panic!("not a tool result: {other:?}"),
        }
    }

    fn user_text(msg: &Arc<Message>) -> String {
        match msg.as_ref() {
            Message::User { content } => content.iter().filter_map(UserContent::as_text).collect::<Vec<_>>().join(""),
            other => panic!("not a user message: {other:?}"),
        }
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
        let mut history: Vec<Message> = (0..6).flat_map(|_| [big(), Message::assistant("x".repeat(budget() / 2))]).collect();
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
