//! Room history sync and rolling compaction for the rig loop.
//!
//! Compaction only changes what is sent to the model. Visible room history
//! files such as `hist.json` are never rewritten.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rig_core::catalog::ModelSpec;
use rig_core::completion::{AssistantContent, Message};
use rig_core::conversation::{Conversation, Entry};
use rig_core::message::{ToolResultContent, UserContent};
use rig_memory::{
    apply_summary, merge_split_turn, prepare_compaction, serialize_conversation, summary_author,
    summary_request, turn_prefix_request, CompactionPreparation, CompactionSettings, SummaryState,
    SUMMARIZATION_SYSTEM_PROMPT,
};
use serde::{Deserialize, Serialize};

use crate::agent::archive::Rec;
use crate::agent::local_model::{
    ChatConfig, DEFAULT_COMPACT_AT_TOKENS, DEFAULT_CONTEXT_WINDOW_TOKENS,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_RESERVE_TOKENS,
};
use rumi_core::protocol::{now_ms, Hist, Phase, Scope, RUMI};

const CHECKPOINT_VERSION: u32 = 1;

#[derive(Clone, Copy)]
pub(crate) struct MemorySettings {
    pub context_window_tokens: u64,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    /// 软触发线：输入涨过它就压一轮，不等窗口塞满。0 表示只按窗口判。
    pub compact_at_tokens: u64,
}

impl MemorySettings {
    pub(crate) fn from_config(config: &ChatConfig) -> Self {
        let context_window_tokens = if config.context_window_tokens == 0 {
            DEFAULT_CONTEXT_WINDOW_TOKENS
        } else {
            config.context_window_tokens
        };
        let mut reserve_tokens = if config.reserve_tokens == 0 {
            DEFAULT_RESERVE_TOKENS
        } else {
            config.reserve_tokens
        };
        let keep_recent_tokens = if config.keep_recent_tokens == 0 {
            DEFAULT_KEEP_RECENT_TOKENS
        } else {
            config.keep_recent_tokens
        };
        // 0 与缺键都落到默认值；默认值远高于任何窗口，所以两者都等于关闭软线，只按窗口余量压。
        let compact_at_tokens = if config.compact_at_tokens == 0 {
            DEFAULT_COMPACT_AT_TOKENS
        } else {
            config.compact_at_tokens
        };
        if reserve_tokens >= context_window_tokens {
            reserve_tokens = DEFAULT_RESERVE_TOKENS.min(context_window_tokens / 2).max(1);
        }
        Self {
            context_window_tokens,
            reserve_tokens,
            keep_recent_tokens,
            compact_at_tokens,
        }
    }

    pub(crate) fn compaction(&self) -> CompactionSettings {
        CompactionSettings {
            enabled: true,
            reserve_tokens: self.reserve_tokens,
            keep_recent_tokens: self.keep_recent_tokens,
        }
    }

    /// 要不要压这一轮：软触发线到了就压，否则仍按窗口余量判。
    /// 软线只让压缩更早发生，不改变窗口判断本身——溢出仍由原来的路兜。
    pub(crate) fn should_compact(&self, tokens: u64) -> bool {
        if self.compact_at_tokens > 0 && tokens > self.compact_at_tokens {
            return true;
        }
        self.compaction()
            .should_compact(tokens, self.context_window_tokens)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryTurn {
    pub id: String,
    pub ts: u64,
    pub from: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub version: u32,
    pub history_key: String,
    pub covered_id: String,
    pub covered_ts: u64,
    pub summary: String,
    pub updated_at_ms: u64,
}

pub(crate) struct PreparedContext {
    pub history: Vec<Message>,
    pub pending: Option<PendingCompact>,
    pub history_messages: usize,
    pub checkpoint_hit: bool,
    pub compacted: bool,
    pub checkpoint_updated: bool,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub elapsed_ms: u64,
}

pub(crate) struct PendingCompact {
    conversation: Conversation,
    pub(crate) preparation: CompactionPreparation,
    after_turns: Vec<HistoryTurn>,
    after_offset: usize,
    history_key: String,
}

pub(crate) struct SummaryPrompts {
    pub history: (String, String),
    pub turn_prefix: Option<(String, String)>,
}

#[derive(Deserialize)]
struct HistDisk {
    #[serde(default)]
    room: Vec<Hist>,
    #[serde(default)]
    dms: Vec<HistDm>,
}

#[derive(Deserialize)]
struct HistDm {
    a: String,
    b: String,
    #[serde(default)]
    log: Vec<Hist>,
}

pub(crate) fn history_key(scope: Scope, asker: &str, to: Option<&str>, runner: &str) -> String {
    match scope {
        Scope::Room => "room".into(),
        Scope::Dm => {
            let peer = to.unwrap_or(runner);
            let (a, b) = if asker <= peer {
                (asker, peer)
            } else {
                (peer, asker)
            };
            format!("dm-{}-{}", sanitize_key(a), sanitize_key(b))
        }
    }
}

pub(crate) fn sanitize_key(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "x".into()
    } else {
        out.chars().take(48).collect()
    }
}

pub(crate) fn checkpoint_dir(data: &Path) -> PathBuf {
    data.join("memory").join("checkpoints")
}

pub(crate) fn checkpoint_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_key(key)))
}

/// Read-only load. Parse failures return an empty list and never rename `hist.json`.
pub(crate) fn load_turns(
    hist_path: &Path,
    history_key: &str,
    asker: &str,
    peer: &str,
    runner: &str,
) -> Vec<HistoryTurn> {
    let Ok(raw) = std::fs::read_to_string(hist_path) else {
        return Vec::new();
    };
    let Ok(disk) = serde_json::from_str::<HistDisk>(&raw) else {
        return Vec::new();
    };
    let items = if history_key == "room" {
        disk.room
    } else if history_key.starts_with("bg-") || history_key.starts_with("task-") {
        // 后台 lane 的 job 级会话（bg-<job>）与任务线（task-<id>）：不读房间聊天，
        // 也不读任何私信。定时与任务执行的上下文由派发文本自带，从近乎空白开始。
        return Vec::new();
    } else if history_key == "dm" || history_key.starts_with("dm-") || !peer.is_empty() {
        let other = if peer.is_empty() { runner } else { peer };
        disk.dms
            .into_iter()
            .find(|dm| same_pair(&dm.a, &dm.b, asker, other))
            .map(|dm| dm.log)
            .unwrap_or_default()
    } else {
        return Vec::new();
    };
    let data = hist_path.parent();
    turns_from_hist(&items, runner, &|job_id, text| {
        data.and_then(|dir| task_result_line(dir, job_id, text))
    })
}

/// 聊天线里任务结果只留一行摘要：全文在任务线里，不灌进聊天上下文。
fn task_result_line(data: &Path, job_id: &str, text: &str) -> Option<String> {
    let task_id = crate::dispatch_log::task::owner(data, job_id)?;
    let title = crate::dispatch_log::task::load(data, &task_id)
        .map(|record| record.title)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| task_id.clone());
    Some(summary_line(&task_id, &title, text))
}

pub(crate) fn summary_line(task_id: &str, title: &str, text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    format!(
        "任务 {task_id}「{}」有结果：{}（全文在该任务里，追问请在 Ruminations 选中该任务）",
        crate::clip_head(title.trim(), 40),
        crate::clip_head(first, 80)
    )
}

fn same_pair(a: &str, b: &str, c: &str, d: &str) -> bool {
    (a == c && b == d) || (a == d && b == c)
}

fn turns_from_hist(
    items: &[Hist],
    runner: &str,
    task_line: &dyn Fn(&str, &str) -> Option<String>,
) -> Vec<HistoryTurn> {
    items
        .iter()
        .filter_map(|item| match item {
            Hist::Msg {
                id, from, text, ts, ..
            } if !text.trim().is_empty() => Some(HistoryTurn {
                id: id.clone(),
                ts: *ts,
                from: from.clone(),
                text: text.clone(),
            }),
            Hist::Prog {
                job_id,
                runner: job_runner,
                phase,
                text,
                ts,
                ..
            } if *phase == Phase::Done && !text.trim().is_empty() => {
                let from = if job_runner.is_empty() {
                    runner.to_string()
                } else {
                    job_runner.clone()
                };
                let text = task_line(job_id, text).unwrap_or_else(|| text.clone());
                Some(HistoryTurn {
                    id: job_id.clone(),
                    ts: *ts,
                    from,
                    text,
                })
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn turns_as_messages(
    turns: &[HistoryTurn],
    asker: &str,
    runner: &str,
    current_prompt: &str,
) -> (Vec<HistoryTurn>, Vec<Message>) {
    let prompt = current_prompt.trim();
    let mut selected: Vec<HistoryTurn> = turns.to_vec();
    if let Some(last) = selected.last() {
        if last.from == asker && last.text.trim() == prompt && !prompt.is_empty() {
            selected.pop();
        }
    }
    let messages = selected
        .iter()
        .map(|turn| turn_message(turn, asker, runner))
        .collect();
    (selected, messages)
}

fn turn_message(turn: &HistoryTurn, asker: &str, runner: &str) -> Message {
    if is_assistant(&turn.from, runner) {
        Message::assistant(turn.text.clone())
    } else if turn.from == asker {
        Message::user(turn.text.clone())
    } else {
        Message::user(format!("{}：{}", turn.from, turn.text))
    }
}

fn message_text(message: &Message) -> String {
    message.rag_text().unwrap_or_default()
}

fn is_assistant(from: &str, runner: &str) -> bool {
    (!runner.is_empty() && from == runner)
        || from == RUMI
        || from == "rumi"
        || from.ends_with("·copilot")
}

pub(crate) fn load_checkpoint(dir: &Path, key: &str) -> Option<Checkpoint> {
    let path = checkpoint_path(dir, key);
    let raw = std::fs::read_to_string(path).ok()?;
    let checkpoint = serde_json::from_str::<Checkpoint>(&raw).ok()?;
    if checkpoint.summary.trim().is_empty() {
        return None;
    }
    Some(checkpoint)
}

pub(crate) fn save_checkpoint(dir: &Path, checkpoint: &Checkpoint) -> Result<(), String> {
    if checkpoint.summary.trim().is_empty() {
        return Err("空摘要不会覆盖检查点".into());
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("检查点目录创建失败：{error}"))?;
    let path = checkpoint_path(dir, &checkpoint.history_key);
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(checkpoint)
        .map_err(|error| format!("检查点序列化失败：{error}"))?;
    std::fs::write(&tmp, body).map_err(|error| format!("检查点写入失败：{error}"))?;
    std::fs::rename(&tmp, &path).map_err(|error| format!("检查点落盘失败：{error}"))?;
    Ok(())
}

pub(crate) fn estimate_request(
    preamble: &str,
    tools: &str,
    history: &[Message],
    prompt: &str,
) -> u64 {
    let mut tokens = estimate_text(preamble).saturating_add(estimate_text(tools));
    for message in history {
        tokens = tokens.saturating_add(message_tokens(message));
    }
    tokens.saturating_add(estimate_text(prompt))
}

fn estimate_text(text: &str) -> u64 {
    if text.is_empty() {
        0
    } else {
        text_tokens(text)
    }
}

/// 一张图片按 4800 字符、4 字符 1 token 折算。
const IMAGE_TOKENS: u64 = 1_200;

/// 宽字符（中日韩、全角标点、한글）按 1 字 1 token，其余按 4 字符 1 token。
///
/// `rig_memory` 默认把整段文本按 UTF-16 长度除以 4 估算，对中文低估约 4 倍：
/// 网关 usage 实测 1000 个中文字记 1057 prompt tokens（约 1 字 1 token），
/// 默认算法只算 250。低估会让 128K 窗口的会话在估算 30K 时就以为还有余量，
/// 压缩几乎永不触发，历史一路涨到超窗。
fn text_tokens(text: &str) -> u64 {
    let (mut wide, mut narrow) = (0u64, 0u64);
    for ch in text.chars() {
        if is_wide(ch) {
            wide += 1;
        } else {
            narrow += 1;
        }
    }
    wide.saturating_add(narrow.div_ceil(4))
}

fn is_wide(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

fn message_tokens(message: &Message) -> u64 {
    match message {
        Message::System { content } => text_tokens(content),
        Message::User { content } => content
            .iter()
            .map(|item| match item {
                UserContent::ToolResult(result) => result
                    .content
                    .iter()
                    .map(|part| match part {
                        ToolResultContent::Text(text) => text_tokens(&text.text),
                        ToolResultContent::Image(_) => IMAGE_TOKENS,
                        ToolResultContent::Json { value } => text_tokens(&value.to_string()),
                    })
                    .fold(0u64, u64::saturating_add),
                UserContent::Text(text) => text_tokens(&text.text),
                UserContent::Image(_) => IMAGE_TOKENS,
                _ => 0,
            })
            .fold(0u64, u64::saturating_add),
        Message::Assistant(reply) => reply
            .content
            .iter()
            .map(|item| match item {
                AssistantContent::Text(text) => text_tokens(&text.text),
                AssistantContent::Reasoning(reasoning) => text_tokens(&reasoning.text),
                AssistantContent::ToolCall(call) => text_tokens(call.function.name.as_str())
                    .saturating_add(text_tokens(
                        &serde_json::to_string(&call.function.arguments).unwrap_or_default(),
                    )),
                _ => 0,
            })
            .fold(0u64, u64::saturating_add),
    }
}

pub(crate) fn plan_context(
    settings: MemorySettings,
    preamble: &str,
    tools: &str,
    turns: &[HistoryTurn],
    current_prompt: &str,
    asker: &str,
    runner: &str,
    history_key: &str,
    checkpoint: Option<Checkpoint>,
    overflowed: bool,
) -> PreparedContext {
    let started = Instant::now();
    let (selected, raw_messages) = turns_as_messages(turns, asker, runner, current_prompt);
    if selected.is_empty() {
        let tokens = estimate_request(preamble, tools, &raw_messages, current_prompt);
        return PreparedContext {
            history: raw_messages,
            pending: None,
            history_messages: 0,
            checkpoint_hit: false,
            compacted: false,
            checkpoint_updated: false,
            tokens_before: tokens,
            tokens_after: tokens,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }
    let tokens_before = estimate_request(preamble, tools, &raw_messages, current_prompt);
    let under_budget = !overflowed && !settings.should_compact(tokens_before);

    if under_budget {
        return PreparedContext {
            history: raw_messages,
            pending: None,
            history_messages: selected.len(),
            checkpoint_hit: false,
            compacted: false,
            checkpoint_updated: false,
            tokens_before,
            tokens_after: tokens_before,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }

    let (after_turns, after_messages, previous, checkpoint_hit) =
        split_after_checkpoint(&selected, &raw_messages, checkpoint.as_ref());

    let mut conversation = Conversation::new();
    if let Some(state) = previous.as_ref() {
        if let Some(text) = state.message() {
            conversation.push(Entry::new(Message::user(text)).by(summary_author()));
        }
    }
    let after_offset = conversation.messages().len();
    conversation.extend(after_messages);

    let seeded_history = messages_of(&conversation);
    let tokens_seeded = estimate_request(preamble, tools, &seeded_history, current_prompt);
    let seeded_fits = !overflowed && !settings.should_compact(tokens_seeded);

    if seeded_fits {
        return PreparedContext {
            history: seeded_history,
            pending: None,
            history_messages: selected.len(),
            checkpoint_hit,
            compacted: false,
            checkpoint_updated: false,
            tokens_before,
            tokens_after: tokens_seeded,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }

    if let Some(preparation) =
        prepare_compaction(&conversation, settings.keep_recent_tokens, overflowed)
    {
        return PreparedContext {
            history: seeded_history,
            pending: Some(PendingCompact {
                conversation,
                preparation,
                after_turns,
                after_offset,
                history_key: history_key.to_string(),
            }),
            history_messages: selected.len(),
            checkpoint_hit,
            compacted: false,
            checkpoint_updated: false,
            tokens_before,
            tokens_after: tokens_seeded,
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
    }

    PreparedContext {
        history: seeded_history,
        pending: None,
        history_messages: selected.len(),
        checkpoint_hit,
        compacted: false,
        checkpoint_updated: false,
        tokens_before,
        tokens_after: tokens_seeded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn split_after_checkpoint(
    turns: &[HistoryTurn],
    messages: &[Message],
    checkpoint: Option<&Checkpoint>,
) -> (Vec<HistoryTurn>, Vec<Message>, Option<SummaryState>, bool) {
    let Some(checkpoint) = checkpoint.filter(|item| !item.summary.trim().is_empty()) else {
        return (turns.to_vec(), messages.to_vec(), None, false);
    };
    if let Some(index) = turns
        .iter()
        .position(|turn| turn.id == checkpoint.covered_id)
    {
        let next = index + 1;
        let state = SummaryState {
            summary: checkpoint.summary.clone(),
            read_files: Vec::new(),
            modified_files: Vec::new(),
        };
        return (
            turns[next..].to_vec(),
            messages[next..].to_vec(),
            Some(state),
            true,
        );
    }
    (turns.to_vec(), messages.to_vec(), None, false)
}

fn messages_of(conversation: &Conversation) -> Vec<Message> {
    conversation
        .messages()
        .iter()
        .map(|message| (**message).clone())
        .collect()
}

pub(crate) fn summary_prompts(
    preparation: &CompactionPreparation,
) -> Result<SummaryPrompts, String> {
    let spec = summary_spec()?;
    let history_req = summary_request(
        &preparation.to_summarize,
        (preparation.previous.as_ref(), ""),
        &spec,
        None,
    )
    .map_err(|error| format!("构造摘要请求失败：{error}"))?;
    let history = request_parts(&history_req);
    let turn_prefix = if preparation.turn_prefix.is_empty() {
        None
    } else {
        let req = turn_prefix_request(&preparation.turn_prefix, "", &spec, None)
            .map_err(|error| format!("构造分段摘要请求失败：{error}"))?;
        Some(request_parts(&req))
    };
    Ok(SummaryPrompts {
        history,
        turn_prefix,
    })
}

fn summary_spec() -> Result<ModelSpec, String> {
    let provider = rig_core::providers::registry::ProviderId::catalog("openai")
        .ok_or_else(|| "无法解析摘要模型规格".to_string())?;
    Ok(ModelSpec::new(provider, "rumi-summarizer")
        .with_context_window(DEFAULT_CONTEXT_WINDOW_TOKENS as u32))
}

fn request_parts(request: &rig_core::completion::CompletionRequest) -> (String, String) {
    let user = request
        .chat_history
        .last()
        .map(|message| message_text(message.as_ref()))
        .unwrap_or_else(|| serialize_conversation(&[] as &[&Message]));
    (SUMMARIZATION_SYSTEM_PROMPT.to_string(), user)
}

pub(crate) fn apply_compact(
    prepared: &mut PreparedContext,
    summary: String,
    prefix: Option<String>,
    checkpoint_dir: Option<&Path>,
) -> bool {
    let Some(mut pending) = prepared.pending.take() else {
        return false;
    };
    if summary.trim().is_empty() {
        prepared.pending = Some(pending);
        prepared.pending = None;
        return false;
    }
    let merged = match prefix {
        Some(_prefix) if pending.preparation.turn_prefix.is_empty() => summary,
        Some(prefix) if prefix.trim().is_empty() => {
            return false;
        }
        Some(prefix) => merge_split_turn(&summary, &prefix),
        None if !pending.preparation.turn_prefix.is_empty() => return false,
        None => summary,
    };
    if merged.trim().is_empty() {
        return false;
    }
    let state = SummaryState {
        summary: merged.clone(),
        read_files: pending.preparation.files.read_files.clone(),
        modified_files: pending.preparation.files.modified_files.clone(),
    };
    if apply_summary(
        &mut pending.conversation,
        &pending.preparation.replaces,
        &state,
    )
    .is_none()
    {
        return false;
    }
    prepared.history = messages_of(&pending.conversation);
    prepared.compacted = true;
    prepared.tokens_after = estimate_tokens_of_history(&prepared.history);
    if let Some(cursor) = covered_cursor(&pending) {
        if let Some(dir) = checkpoint_dir {
            let checkpoint = Checkpoint {
                version: CHECKPOINT_VERSION,
                history_key: pending.history_key.clone(),
                covered_id: cursor.id,
                covered_ts: cursor.ts,
                summary: merged,
                updated_at_ms: now_ms(),
            };
            if save_checkpoint(dir, &checkpoint).is_ok() {
                prepared.checkpoint_updated = true;
            }
        }
    }
    true
}

pub(crate) fn estimate_tokens_of_messages(messages: &[Message]) -> u64 {
    estimate_tokens_of_history(messages)
}

pub(crate) fn plan_message_compact(
    settings: MemorySettings,
    history: &[Message],
) -> Option<(Conversation, CompactionPreparation)> {
    let mut conversation = Conversation::new();
    conversation.extend(history.iter().cloned());
    let preparation = prepare_compaction(&conversation, settings.keep_recent_tokens, false)?;
    Some((conversation, preparation))
}

pub(crate) fn apply_message_compact(
    conversation: &mut Conversation,
    preparation: &CompactionPreparation,
    summary: String,
    prefix: Option<String>,
) -> Option<Vec<Message>> {
    if summary.trim().is_empty() {
        return None;
    }
    let merged = match prefix {
        Some(_prefix) if preparation.turn_prefix.is_empty() => summary,
        Some(prefix) if prefix.trim().is_empty() => return None,
        Some(prefix) => merge_split_turn(&summary, &prefix),
        None if !preparation.turn_prefix.is_empty() => return None,
        None => summary,
    };
    if merged.trim().is_empty() {
        return None;
    }
    let state = SummaryState {
        summary: merged,
        read_files: preparation.files.read_files.clone(),
        modified_files: preparation.files.modified_files.clone(),
    };
    apply_summary(conversation, &preparation.replaces, &state)?;
    Some(messages_of(conversation))
}

fn estimate_tokens_of_history(history: &[Message]) -> u64 {
    history
        .iter()
        .map(message_tokens)
        .fold(0, u64::saturating_add)
}

fn covered_cursor(pending: &PendingCompact) -> Option<HistoryTurn> {
    let last = pending.preparation.to_summarize.last()?;
    let messages = pending.conversation.messages();
    // After apply_summary the original Arcs in to_summarize may no longer be in the conversation.
    // Map by position recorded before apply: to_summarize were the raw after-checkpoint messages
    // following the optional summary prefix.
    let start = pending.after_offset;
    // Find last to_summarize among the pre-apply after messages by walking after_turns length.
    // We stored after_turns aligned with messages after after_offset *before* apply; use the
    // count of to_summarize items that originated there.
    let count = pending.preparation.to_summarize.len();
    if count == 0 {
        return None;
    }
    pending.after_turns.get(count - 1).cloned().or_else(|| {
        let _ = (last, messages, start);
        None
    })
}

pub(crate) fn is_context_overflow(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("413")
        || lower.contains("payload too large")
        || lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("maximum context")
        || lower.contains("too many tokens")
        || lower.contains("input length")
        || lower.contains("context_length")
}

/// 记一条上下文预算事件。工具面三项（下发数、按需数、schema 字符数）一并落盘，
/// 用来发现“schema 又长胖但估算没跟上”的回退。
pub(crate) fn log_memory(
    rec: Option<&Arc<Rec>>,
    prepared: &PreparedContext,
    overflow_retry: bool,
    tools_advertised: usize,
    tools_deferred: usize,
    tools_schema_chars: usize,
) {
    let Some(rec) = rec else {
        return;
    };
    let body = serde_json::json!({
        "type": "rig.memory",
        "history_messages": prepared.history_messages,
        "checkpoint_hit": prepared.checkpoint_hit,
        "compacted": prepared.compacted,
        "checkpoint_updated": prepared.checkpoint_updated,
        "tokens_before": prepared.tokens_before,
        "tokens_after": prepared.tokens_after,
        "tools_advertised": tools_advertised,
        "tools_deferred": tools_deferred,
        "tools_schema_chars": tools_schema_chars,
        "elapsed_ms": prepared.elapsed_ms,
        "overflow_retry": overflow_retry,
    });
    rec.event(&body.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::{Hist, Phase, Scope};

    fn turn(id: &str, ts: u64, from: &str, text: &str) -> HistoryTurn {
        HistoryTurn {
            id: id.into(),
            ts,
            from: from.into(),
            text: text.into(),
        }
    }

    fn settings(window: u64, reserve: u64, keep: u64) -> MemorySettings {
        MemorySettings {
            context_window_tokens: window,
            reserve_tokens: reserve,
            keep_recent_tokens: keep,
            compact_at_tokens: 0,
        }
    }

    /// 软触发线：窗口还空着也要先压，0 则退回只按窗口判。
    #[test]
    fn soft_threshold_compacts_before_the_window_fills() {
        let window_only = settings(128_000, 16_384, 20_000);
        assert!(
            !window_only.should_compact(42_208),
            "窗口线 112K 未到，不该压"
        );

        let soft = MemorySettings {
            compact_at_tokens: 48_000,
            ..settings(128_000, 16_384, 20_000)
        };
        assert!(soft.should_compact(50_578), "涨过 48K 就压");
        assert!(!soft.should_compact(42_208), "42K 不压");
        assert!(soft.should_compact(120_000), "窗口线仍生效");

        let off = MemorySettings {
            compact_at_tokens: 0,
            ..settings(128_000, 16_384, 20_000)
        };
        assert!(!off.should_compact(60_000), "0 关闭软线");
    }

    #[test]
    fn token_estimate_counts_cjk_by_character() {
        // 网关 usage 实测：1000 个中文字 = 1057 prompt tokens，即 1 字≈1 token。
        assert_eq!(text_tokens(&"中".repeat(1000)), 1000);
        assert_eq!(text_tokens(&"a".repeat(1000)), 250);
        // 全角标点与韩文同属宽字符。
        assert_eq!(text_tokens("，。："), 3);
        assert_eq!(text_tokens("한글"), 2);
    }

    #[test]
    fn token_estimate_includes_preamble_and_tools() {
        let history = vec![Message::user("中".repeat(400))];
        let tokens = estimate_request(&"中".repeat(100), &"a".repeat(400), &history, "");
        assert_eq!(tokens, 100 + 100 + 400);
    }

    #[test]
    fn drops_duplicate_current_prompt() {
        let turns = vec![
            turn("m1", 1, "陈思远", "先看日程"),
            turn("m2", 2, "rumi", "日程已列出"),
            turn("m3", 3, "陈思远", "继续"),
        ];
        let (selected, messages) = turns_as_messages(&turns, "陈思远", "rumi", "继续");
        assert_eq!(selected.len(), 2);
        assert_eq!(messages.len(), 2);
        assert_eq!(selected[0].id, "m1");
        assert_eq!(selected[1].id, "m2");
    }

    #[test]
    fn keeps_non_matching_last_user_turn() {
        let turns = vec![turn("m1", 1, "陈思远", "先看日程")];
        let (selected, _) = turns_as_messages(&turns, "陈思远", "rumi", "继续");
        assert_eq!(selected.len(), 1);
    }

    #[test]
    fn labels_other_speakers() {
        let turns = vec![turn("m1", 1, "林秋白", "这个问题交给你")];
        let (_, messages) = turns_as_messages(&turns, "陈思远", "rumi", "跟进");
        assert!(message_text(&messages[0]).contains("林秋白"));
        assert!(message_text(&messages[0]).contains("这个问题交给你"));
    }

    #[test]
    fn treats_copilot_suffix_as_assistant() {
        assert!(is_assistant("mac-mini·copilot", "rumi"));
        assert!(is_assistant("rumi", "rumi"));
        assert!(!is_assistant("陈思远", "rumi"));
    }

    #[test]
    fn history_key_is_stable_and_safe() {
        let key = history_key(Scope::Dm, "陈思远", Some("林秋白"), "rumi");
        assert!(key.starts_with("dm-"));
        assert!(!key.contains('/'));
        assert!(!key.contains('\0'));
        let swapped = history_key(Scope::Dm, "林秋白", Some("陈思远"), "rumi");
        assert_eq!(key, swapped);
        assert_eq!(history_key(Scope::Room, "陈思远", None, "rumi"), "room");
    }

    #[test]
    fn under_budget_sends_full_original_even_with_checkpoint() {
        let turns = vec![
            turn("m1", 1, "陈思远", "先看日程"),
            turn("m2", 2, "rumi", "日程已列出"),
        ];
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            covered_id: "m1".into(),
            covered_ts: 1,
            summary: "已讨论日程".into(),
            updated_at_ms: 10,
        };
        let prepared = plan_context(
            settings(128_000, 16_384, 20_000),
            "你是助手",
            "",
            &turns,
            "继续",
            "陈思远",
            "rumi",
            "room",
            Some(checkpoint),
            false,
        );
        assert!(!prepared.checkpoint_hit);
        assert!(!prepared.compacted);
        assert!(prepared.pending.is_none());
        assert_eq!(prepared.history_messages, 2);
        assert!(prepared
            .history
            .iter()
            .any(|m| message_text(m).contains("先看日程")));
    }

    #[test]
    fn uses_checkpoint_and_compacts_when_over_budget() {
        let mut turns = Vec::new();
        for i in 0..40 {
            turns.push(turn(
                &format!("u{i}"),
                i * 2,
                "陈思远",
                &"此前讨论细节，".repeat(80),
            ));
            turns.push(turn(
                &format!("a{i}"),
                i * 2 + 1,
                "rumi",
                &"对应回复细节，".repeat(80),
            ));
        }
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            covered_id: "a5".into(),
            covered_ts: 11,
            summary: "较早的检查点摘要".into(),
            updated_at_ms: 10,
        };
        let prepared = plan_context(
            settings(2_000, 200, 400),
            "你是助手",
            "",
            &turns,
            "请继续跟进那个",
            "陈思远",
            "rumi",
            "room",
            Some(checkpoint),
            false,
        );
        assert!(prepared.checkpoint_hit);
        assert!(
            prepared.pending.is_some()
                || prepared
                    .history
                    .iter()
                    .any(|m| message_text(m).contains("较早的检查点摘要")
                        || message_text(m).contains("summary")
                        || message_text(m).contains("<"))
        );
        if let Some(pending) = prepared.pending.as_ref() {
            assert!(
                !pending.preparation.to_summarize.is_empty()
                    || !pending.preparation.replaces.is_empty()
            );
            let prompts = summary_prompts(&pending.preparation);
            if let Err(error) = prompts {
                panic!("{error}");
            }
        }
    }

    #[test]
    fn apply_compact_persists_and_skips_empty_summary() {
        let dir = crate::test_util::scratch();
        let ckpt = dir.join("memory").join("checkpoints");
        let mut turns = Vec::new();
        for i in 0..30 {
            turns.push(turn(
                &format!("u{i}"),
                i * 2,
                "陈思远",
                &"房间讨论内容，".repeat(60),
            ));
            turns.push(turn(
                &format!("a{i}"),
                i * 2 + 1,
                "rumi",
                &"助手答复内容，".repeat(60),
            ));
        }
        let mut prepared = plan_context(
            settings(1_500, 200, 300),
            "你是助手",
            "",
            &turns,
            "继续",
            "陈思远",
            "rumi",
            "room",
            None,
            false,
        );
        assert!(prepared.pending.is_some(), "expected compaction plan");
        assert!(!apply_compact(
            &mut prepared,
            "   ".into(),
            None,
            Some(&ckpt)
        ));
        assert!(load_checkpoint(&ckpt, "room").is_none());

        let mut prepared = plan_context(
            settings(1_500, 200, 300),
            "你是助手",
            "",
            &turns,
            "继续",
            "陈思远",
            "rumi",
            "room",
            None,
            false,
        );
        let prefix = prepared.pending.as_ref().and_then(|pending| {
            if pending.preparation.turn_prefix.is_empty() {
                None
            } else {
                Some("分段上下文：虚构项目后半轮".into())
            }
        });
        assert!(
            apply_compact(
                &mut prepared,
                "结构化检查点：已讨论虚构项目进度".into(),
                prefix,
                Some(&ckpt),
            ),
            "apply_compact should accept a non-empty summary"
        );
        assert!(prepared.compacted);
        let stored = load_checkpoint(&ckpt, "room").expect("checkpoint");
        assert!(stored.summary.contains("虚构项目进度"));
        assert!(!stored.covered_id.is_empty());

        // empty summary must not overwrite
        let mut again = plan_context(
            settings(1_500, 200, 300),
            "你是助手",
            "",
            &turns,
            "继续",
            "陈思远",
            "rumi",
            "room",
            Some(stored.clone()),
            true,
        );
        if again.pending.is_some() {
            assert!(!apply_compact(&mut again, String::new(), None, Some(&ckpt)));
        }
        let still = load_checkpoint(&ckpt, "room").expect("kept");
        assert_eq!(still.summary, stored.summary);
        assert_eq!(still.covered_id, stored.covered_id);
    }

    #[test]
    fn load_turns_is_read_only_and_skips_invalid_file() {
        let dir = crate::test_util::scratch();
        let path = dir.join("hist.json");
        std::fs::write(&path, "not-json").unwrap();
        let turns = load_turns(&path, "room", "陈思远", "", "rumi");
        assert!(turns.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not-json");
        assert!(!dir.join("hist.json.bak").exists());
    }

    #[test]
    fn load_turns_reads_room_and_dm_and_ignores_unsettled() {
        let dir = crate::test_util::scratch();
        let path = dir.join("hist.json");
        let disk = serde_json::json!({
            "room": [
                {"t":"sys","text":"忽略系统","ts":1},
                {"t":"msg","id":"m1","scope":"room","from":"陈思远","text":"房间提问","ts":2},
                {"t":"prog","job_id":"j1","scope":"room","asker":"陈思远","runner":"rumi","phase":"thinking","text":"进行中","ts":3},
                {"t":"prog","job_id":"j2","scope":"room","asker":"陈思远","runner":"rumi","phase":"done","text":"房间答复","ts":4}
            ],
            "dms": [
                {"a":"陈思远","b":"林秋白","log":[
                    {"t":"msg","id":"d1","scope":"dm","from":"陈思远","to":"林秋白","text":"私聊提问","ts":5},
                    {"t":"msg","id":"d2","scope":"dm","from":"林秋白","to":"陈思远","text":"私聊答复","ts":6}
                ]}
            ]
        });
        std::fs::write(&path, disk.to_string()).unwrap();
        let room = load_turns(&path, "room", "陈思远", "", "rumi");
        assert_eq!(room.len(), 2);
        assert_eq!(room[0].text, "房间提问");
        assert_eq!(room[1].text, "房间答复");
        let dm = load_turns(&path, "dm-x", "陈思远", "林秋白", "rumi");
        assert_eq!(dm.len(), 2);
        assert_eq!(dm[0].text, "私聊提问");
    }

    #[test]
    fn background_lane_session_reads_no_chat_history() {
        let dir = crate::test_util::scratch();
        let path = dir.join("hist.json");
        let disk = serde_json::json!({
            "room": [
                {"t":"msg","id":"m1","scope":"room","from":"陈思远","text":"房间提问","ts":2}
            ],
            "dms": [
                {"a":"陈思远","b":"林秋白","log":[
                    {"t":"msg","id":"d1","scope":"dm","from":"陈思远","to":"林秋白","text":"私聊提问","ts":5}
                ]}
            ]
        });
        std::fs::write(&path, disk.to_string()).unwrap();
        let key = crate::agent::task_thread::background_key("j9");
        assert_eq!(key, "bg-j9");
        // 后台 lane：即使带 peer，也不从房间/私信里拿一行历史。
        assert!(load_turns(&path, &key, "陈思远", "林秋白", "rumi").is_empty());
        assert!(load_turns(&path, &key, "陈思远", "", "rumi").is_empty());
        // 交互 lane 照旧读房间。
        assert_eq!(load_turns(&path, "room", "陈思远", "", "rumi").len(), 1);
    }

    #[test]
    fn empty_history_never_uses_checkpoint_under_budget() {
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            covered_id: "m1".into(),
            covered_ts: 1,
            summary: "旧摘要".into(),
            updated_at_ms: 10,
        };
        let prepared = plan_context(
            settings(128_000, 16_384, 20_000),
            "你是助手",
            "",
            &[],
            "继续",
            "陈思远",
            "rumi",
            "room",
            Some(checkpoint),
            false,
        );
        assert_eq!(prepared.history_messages, 0);
        assert!(!prepared.checkpoint_hit);
        assert!(prepared.history.is_empty());
        assert!(prepared.pending.is_none());
    }

    #[test]
    fn empty_history_never_uses_checkpoint_when_overflow_retry() {
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            covered_id: "m1".into(),
            covered_ts: 1,
            summary: "旧摘要".into(),
            updated_at_ms: 10,
        };
        let prepared = plan_context(
            settings(2_000, 200, 400),
            "你是助手",
            "",
            &[],
            "继续",
            "陈思远",
            "rumi",
            "room",
            Some(checkpoint),
            true,
        );
        assert_eq!(prepared.history_messages, 0);
        assert!(!prepared.checkpoint_hit);
        assert!(prepared.history.is_empty());
        assert!(prepared.pending.is_none());
    }

    #[test]
    fn checkpoint_is_ignored_when_covered_id_missing() {
        let turns = vec![
            turn("m1", 1, "陈思远", "先看日程"),
            turn("m2", 2, "rumi", "日程已列出"),
        ];
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            covered_id: "missing-id".into(),
            covered_ts: 1,
            summary: "旧摘要".into(),
            updated_at_ms: 10,
        };
        let prepared = plan_context(
            settings(2_000, 200, 400),
            "你是助手",
            "",
            &turns,
            "继续",
            "陈思远",
            "rumi",
            "room",
            Some(checkpoint),
            true,
        );
        assert!(!prepared.checkpoint_hit);
        assert!(!prepared
            .history
            .iter()
            .any(|message| message_text(message).contains("旧摘要")));
    }

    #[test]
    fn overflow_error_detection() {
        assert!(is_context_overflow(
            "Rig loop 失败：ProviderResponseError: status 413 Payload Too Large"
        ));
        assert!(is_context_overflow("context length exceeded"));
        assert!(!is_context_overflow("connection reset"));
    }

    #[test]
    fn log_line_has_counts_only() {
        let dir = crate::test_util::scratch();
        let rec =
            crate::agent::archive::open_turn(&dir, "fictional-job", "陈思远", "继续").unwrap();
        let prepared = PreparedContext {
            history: Vec::new(),
            pending: None,
            history_messages: 12,
            checkpoint_hit: true,
            compacted: true,
            checkpoint_updated: true,
            tokens_before: 90_000,
            tokens_after: 21_000,
            elapsed_ms: 42,
        };
        log_memory(Some(&rec), &prepared, true, 7, 3, 12_345);
        drop(rec);
        // Find the turn log file and ensure the event is numeric / boolean only.
        let mut found = false;
        for entry in std::fs::read_dir(dir.join("log").join("t")).unwrap() {
            let path = entry.unwrap().path();
            let body = std::fs::read_to_string(&path).unwrap();
            if body.contains("rig.memory") {
                found = true;
                assert!(body.contains("\"history_messages\":12"));
                assert!(body.contains("\"checkpoint_hit\":true"));
                assert!(body.contains("\"compacted\":true"));
                assert!(body.contains("\"overflow_retry\":true"));
                assert!(!body.contains("http://"));
                assert!(!body.contains("ws://"));
                assert!(!body.to_ascii_lowercase().contains("authorization"));
                assert!(!body.contains("magic_link"));
            }
        }
        assert!(found, "expected rig.memory event in turn log");
    }

    #[test]
    fn hist_enum_roundtrip_compiles() {
        let _ = Hist::Sys {
            text: "x".into(),
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        };
        let _ = Phase::Done;
        let _ = Scope::Room;
    }
}
