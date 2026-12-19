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
use tokio::sync::watch;

use crate::agent::archive::Rec;
use crate::agent::model_gateway::{
    chat_completion, ChatConfig, ModelError, DEFAULT_COMPACT_AT_TOKENS,
    DEFAULT_CONTEXT_WINDOW_TOKENS, DEFAULT_HISTORY_TRIM_AT_TOKENS, DEFAULT_KEEP_HEAD_TOKENS,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_RESERVE_TOKENS, DEFAULT_TOOL_RESULT_HEAD_CHARS,
};
use rumi_core::protocol::{now_ms, Hist, Phase, Scope, RUMI, STOPPED};

const CHECKPOINT_VERSION: u32 = 2;

#[derive(Clone, Copy)]
pub(crate) struct MemorySettings {
    pub context_window_tokens: u64,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    /// 首部原文保留预算（方案 B）：开头的轮次逐字保留，摘要只盖中间段。
    pub keep_head_tokens: u64,
    /// 软触发线：输入涨过它就压一轮，不等窗口塞满。0 表示只按窗口判。
    pub compact_at_tokens: u64,
    /// 回合内工具输出压缩触发线（token）；与 compact_at_tokens 取更早者。
    pub history_trim_at_tokens: u64,
    /// 工具输出压缩保留的开头字符数。
    pub tool_result_head_chars: usize,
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
        let keep_head_tokens = if config.keep_head_tokens == 0 {
            DEFAULT_KEEP_HEAD_TOKENS
        } else {
            config.keep_head_tokens
        };
        let history_trim_at_tokens = if config.history_trim_at_tokens == 0 {
            DEFAULT_HISTORY_TRIM_AT_TOKENS
        } else {
            config.history_trim_at_tokens
        };
        let tool_result_head_chars = usize::try_from(if config.tool_result_head_chars == 0 {
            DEFAULT_TOOL_RESULT_HEAD_CHARS
        } else {
            config.tool_result_head_chars
        })
        .unwrap_or(usize::MAX);
        if reserve_tokens >= context_window_tokens {
            reserve_tokens = DEFAULT_RESERVE_TOKENS.min(context_window_tokens / 2).max(1);
        }
        Self {
            context_window_tokens,
            reserve_tokens,
            keep_recent_tokens,
            keep_head_tokens,
            compact_at_tokens,
            history_trim_at_tokens,
            tool_result_head_chars,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HistoryTurn {
    pub id: String,
    pub ts: u64,
    pub from: String,
    pub text: String,
    /// 结构化任务关联：回程结果行自带卡号与结果标记，续问据此接上原卡。
    pub task_id: String,
    pub tag: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub version: u32,
    pub history_key: String,
    /// 首部原文的最后一条轮次 ID；摘要只盖它之后到 covered_id 的中间段。
    /// 旧版（v1）检查点没有这个键，读回为空，按旧语义回放并在下次压缩时迁移。
    #[serde(default)]
    pub head_id: String,
    pub covered_id: String,
    pub covered_ts: u64,
    pub summary: String,
    pub updated_at_ms: u64,
}

pub(crate) struct PreparedContext {
    pub history: Vec<Message>,
    pending: Option<PendingCompact>,
    pub history_messages: usize,
    pub checkpoint_hit: bool,
    pub compacted: bool,
    pub checkpoint_updated: bool,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub elapsed_ms: u64,
}

impl PreparedContext {
    pub(super) fn needs_compaction(&self) -> bool {
        self.pending.is_some()
    }
}

struct PendingCompact {
    /// 首部原文，压缩后原样放回历史最前。
    head: Vec<Message>,
    head_id: Option<String>,
    /// 可压区：旧摘要（若有）＋其后原文；首部不在其中，不会被摘要。
    conversation: Conversation,
    preparation: CompactionPreparation,
    covered: Option<(String, u64)>,
    history_key: String,
}

struct SummaryPrompts {
    pub history: (String, String),
    pub turn_prefix: Option<(String, String)>,
}

#[derive(Deserialize)]
struct RoomHistory {
    #[serde(default)]
    room: Vec<Hist>,
}

#[derive(Deserialize)]
struct DmHistory<'a> {
    #[serde(default, borrow)]
    dms: Vec<HistDm<'a>>,
}

#[derive(Deserialize)]
struct HistDm<'a> {
    a: String,
    b: String,
    #[serde(borrow)]
    log: Option<&'a serde_json::value::RawValue>,
}

fn decode_history(raw: &str, asker: &str, dm_peer: Option<&str>) -> serde_json::Result<Vec<Hist>> {
    let Some(other) = dm_peer else {
        return Ok(serde_json::from_str::<RoomHistory>(raw)?.room);
    };
    let disk = serde_json::from_str::<DmHistory<'_>>(raw)?;
    disk.dms
        .into_iter()
        .find(|dm| same_pair(&dm.a, &dm.b, asker, other))
        .and_then(|dm| dm.log)
        .map_or_else(|| Ok(Vec::new()), |log| serde_json::from_str(log.get()))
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

/// Read-only load of the selected chat scope. Errors never rename `hist.json`.
pub(crate) fn load_turns(
    hist_path: &Path,
    history_key: &str,
    asker: &str,
    peer: &str,
    runner: &str,
) -> Vec<HistoryTurn> {
    let dm_peer = if history_key == "room" {
        None
    } else if history_key.starts_with("bg-") || history_key.starts_with("task-") {
        // 后台 lane 的 job 级会话（bg-<job>）与任务线（task-<id>）：不读房间聊天，
        // 也不读任何私信。定时与任务执行的上下文由派发文本自带，从近乎空白开始。
        return Vec::new();
    } else if history_key == "dm" || history_key.starts_with("dm-") || !peer.is_empty() {
        Some(if peer.is_empty() { runner } else { peer })
    } else {
        return Vec::new();
    };
    let raw = match std::fs::read_to_string(hist_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            eprintln!("读聊天历史 {}：{error}", hist_path.display());
            return Vec::new();
        }
    };
    let items = match decode_history(&raw, asker, dm_peer) {
        Ok(items) => items,
        Err(error) => {
            eprintln!("解析聊天历史 {}：{error}", hist_path.display());
            return Vec::new();
        }
    };
    let data = hist_path.parent();
    turns_from_hist(&items, runner, &|job_id, task_id, text| {
        data.and_then(|dir| task_result_line(dir, job_id, task_id, text))
    })
}

/// 任务开场回读来源会话：按卡上记的会话键（`room` / `dm-<a>-<b>`）直接取那段对话原文，
/// 不靠工具事件提炼成文字。取建卡前的最近若干轮；有 `anchor_job` 时截到锚点那一轮。
pub(crate) fn origin_session_turns(
    data: &Path,
    session_key: &str,
    anchor_job: &str,
    before_ms: u64,
) -> Vec<HistoryTurn> {
    const LIMIT: usize = 12;
    const CLIP: usize = 1_200;
    let key = session_key.trim();
    if key.is_empty() || key.starts_with("task-") || key.starts_with("bg-") {
        return Vec::new();
    }
    let raw = match std::fs::read_to_string(data.join("hist.json")) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            eprintln!("读来源会话历史：{error}");
            return Vec::new();
        }
    };
    let items = match origin_session_items(&raw, key) {
        Ok(items) => items,
        Err(error) => {
            eprintln!("解析来源会话历史：{error}");
            return Vec::new();
        }
    };
    let mut turns: Vec<HistoryTurn> = turns_from_hist(&items, RUMI, &|job_id, task_id, text| {
        task_result_line(data, job_id, task_id, text)
    })
    .into_iter()
    .filter(|turn| before_ms == 0 || turn.ts <= before_ms)
    .collect();
    let anchor = anchor_job.trim();
    if let Some(index) = turns
        .iter()
        .rposition(|turn| !anchor.is_empty() && turn.id == anchor)
    {
        turns.truncate(index + 1);
    }
    if turns.len() > LIMIT {
        turns.drain(..turns.len() - LIMIT);
    }
    for turn in &mut turns {
        turn.id = format!("origin#{}", turn.id);
        turn.text = crate::clip_head(&turn.text, CLIP);
    }
    turns
}

fn origin_session_items(raw: &str, key: &str) -> serde_json::Result<Vec<Hist>> {
    if key == "room" {
        return decode_history(raw, "", None);
    }
    let Some(_) = key.strip_prefix("dm-") else {
        return Ok(Vec::new());
    };
    let value: serde_json::Value = serde_json::from_str(raw)?;
    let Some(dms) = value.get("dms").and_then(|dms| dms.as_array()) else {
        return Ok(Vec::new());
    };
    for dm in dms {
        let a = dm.get("a").and_then(|v| v.as_str()).unwrap_or("");
        let b = dm.get("b").and_then(|v| v.as_str()).unwrap_or("");
        if history_key(Scope::Dm, a, Some(b), "") != key {
            continue;
        }
        let Some(log) = dm.get("log") else {
            return Ok(Vec::new());
        };
        return serde_json::from_value(log.clone());
    }
    Ok(Vec::new())
}

/// 聊天线里任务结果只留一行摘要：全文在任务线里，不灌进聊天上下文。
fn task_result_line(data: &Path, job_id: &str, task_id: &str, text: &str) -> Option<String> {
    let task_id = if task_id.trim().is_empty() {
        crate::ledger::task::owner(data, job_id)?
    } else {
        task_id.to_string()
    };
    let title = crate::ledger::task::load(data, &task_id)
        .map(|record| record.title)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| task_id.clone());
    Some(crate::prompts::runtime::task_result_history_line(
        &task_id, &title, text,
    ))
}

fn same_pair(a: &str, b: &str, c: &str, d: &str) -> bool {
    (a == c && b == d) || (a == d && b == c)
}

fn turns_from_hist(
    items: &[Hist],
    runner: &str,
    task_line: &dyn Fn(&str, &str, &str) -> Option<String>,
) -> Vec<HistoryTurn> {
    items
        .iter()
        .filter_map(|item| match item {
            Hist::Msg {
                id,
                from,
                text,
                ts,
                tag,
                task_id,
                ..
            } if !rumi_core::protocol::is_session_update_tag(tag) && !text.trim().is_empty() => {
                Some(HistoryTurn {
                    id: id.clone(),
                    ts: *ts,
                    from: from.clone(),
                    text: text.clone(),
                    task_id: task_id.clone(),
                    tag: tag.clone(),
                })
            }
            Hist::Prog {
                job_id,
                runner: job_runner,
                phase,
                text,
                ts,
                turn,
                tag,
                task_id,
                ..
            } if matches!(phase, Phase::Done | Phase::Error) && !text.trim().is_empty() => {
                let from = if job_runner.is_empty() {
                    runner.to_string()
                } else {
                    job_runner.clone()
                };
                let body = turn.map_or(text.as_str(), |stats| stats.without_legacy_suffix(text));
                let text = if *phase == Phase::Done {
                    task_line(job_id, task_id, body).unwrap_or_else(|| body.to_string())
                } else {
                    body.to_string()
                };
                Some(HistoryTurn {
                    id: job_id.clone(),
                    ts: *ts,
                    from,
                    text,
                    task_id: task_id.clone(),
                    tag: tag.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn prior_turns<'a>(
    turns: &'a [HistoryTurn],
    asker: &str,
    current_prompt: &str,
) -> &'a [HistoryTurn] {
    let prompt = current_prompt.trim();
    if let Some((last, prior)) = turns.split_last() {
        if !prompt.is_empty()
            && rumi_core::protocol::same_agent(&last.from, asker)
            && last.text.trim() == prompt
        {
            return prior;
        }
    }
    turns
}

fn turn_message(turn: &HistoryTurn, asker: &str, runner: &str) -> Message {
    if is_assistant(&turn.from, runner) {
        Message::assistant(turn.text.clone())
    } else if rumi_core::protocol::same_agent(&turn.from, asker) {
        Message::user(turn.text.clone())
    } else {
        Message::user(format!("{}：{}", turn.from, turn.text))
    }
}

fn message_text(message: &Message) -> String {
    message.rag_text().unwrap_or_default()
}

fn is_assistant(from: &str, runner: &str) -> bool {
    // 身份按结构比：自己的回灌行写成 `*/<device>/<agent>` 时也是自己的话，
    // 否则会被当成「别人说的」，正文前还挂着地址串。
    (!runner.is_empty() && rumi_core::protocol::same_agent(from, runner))
        || from == RUMI
        || from == "rumi"
        || from.ends_with("·assistant")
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
    let path = checkpoint_path(dir, &checkpoint.history_key);
    rig_tools::fs::write_json(&path, checkpoint)
        .map_err(|error| format!("检查点落盘失败 {}：{error}", path.display()))
}

/// 一张图片按 4800 字符、4 字符 1 token 折算。
const IMAGE_TOKENS: u64 = 1_200;

/// 宽字符（中日韩、全角标点、한글）按 1 字 1 token，其余按 4 字符 1 token。
///
/// `rig_memory` 默认把整段文本按 UTF-16 长度除以 4 估算，对中文低估约 4 倍：
/// 网关 usage 实测 1000 个中文字记 1057 prompt tokens（约 1 字 1 token），
/// 默认算法只算 250。低估会让 128K 窗口的会话在估算 30K 时就以为还有余量，
/// 压缩几乎永不触发，历史一路涨到超窗。
pub(super) fn text_tokens(text: &str) -> u64 {
    text_tokens_and_chars(text).0
}

pub(super) fn text_tokens_and_chars(text: &str) -> (u64, usize) {
    if text.is_ascii() {
        return ((text.len() as u64).div_ceil(4), text.len());
    }
    let (mut wide, mut narrow) = (0usize, 0usize);
    for ch in text.chars() {
        if is_wide(ch) {
            wide += 1;
        } else {
            narrow += 1;
        }
    }
    (
        (wide as u64).saturating_add((narrow as u64).div_ceil(4)),
        wide + narrow,
    )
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

pub(super) fn message_tokens(message: &Message) -> u64 {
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

pub(crate) fn plan_context<'a>(
    settings: MemorySettings,
    preamble: &str,
    tool_tokens: u64,
    turns: &[HistoryTurn],
    current_prompt: &str,
    asker: &str,
    runner: &str,
    history_key: &str,
    checkpoint: impl FnOnce() -> Option<&'a Checkpoint>,
    overflowed: bool,
) -> PreparedContext {
    let started = Instant::now();
    let selected = prior_turns(turns, asker, current_prompt);
    let raw_messages: Vec<_> = selected
        .iter()
        .map(|turn| turn_message(turn, asker, runner))
        .collect();
    let fixed_tokens = text_tokens(preamble)
        .saturating_add(tool_tokens)
        .saturating_add(text_tokens(current_prompt));
    let tokens_before = fixed_tokens.saturating_add(estimate_tokens_of_history(&raw_messages));
    let under_budget = !overflowed && !settings.should_compact(tokens_before);

    if selected.is_empty() || under_budget {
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

    let (head_end, after_start, previous) = checkpoint_prefix(selected, checkpoint());
    let checkpoint_hit = previous.is_some();

    // 回放视图：首部原文＋旧摘要＋其后原文。旧版（v1）检查点没有首部边界，
    // 摘要已盖住开头，head_end 为 0，按旧语义回放。
    let mut seeded_history = raw_messages[..head_end].to_vec();
    if let Some(state) = previous.as_ref() {
        if let Some(text) = state.message() {
            seeded_history.push(Message::user(text));
        }
    }
    seeded_history.extend(raw_messages[after_start..].iter().cloned());

    let tokens_seeded = if checkpoint_hit {
        fixed_tokens.saturating_add(estimate_tokens_of_history(&seeded_history))
    } else {
        tokens_before
    };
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

    // 方案 B：只对中间段做摘要，首尾保留原文。v2 检查点沿用既有首部边界，
    // 原文段跨压缩保持稳定；无检查点或旧版检查点按预算重定首部。旧版摘要
    // 盖住过首部，而 hist.json 从不裁剪、原文齐全，弃旧摘要从原文重压一次
    // 即完成迁移，不丢内容。
    let (compact_head, compact_after, compact_previous) = if head_end > 0 {
        (head_end, after_start, previous.as_ref())
    } else {
        let head = head_len(selected, asker, runner, settings.keep_head_tokens);
        (head, head, None)
    };
    let mut conversation = Conversation::new();
    if let Some(state) = compact_previous {
        if let Some(text) = state.message() {
            conversation.push(Entry::new(Message::user(text)).by(summary_author()));
        }
    }
    conversation.extend(raw_messages[compact_after..].iter().cloned());

    if let Some(preparation) =
        prepare_compaction(&conversation, settings.keep_recent_tokens, overflowed)
    {
        let covered = preparation
            .to_summarize
            .len()
            .checked_sub(1)
            .and_then(|index| selected[compact_after..].get(index))
            .map(|turn| (turn.id.clone(), turn.ts));
        return PreparedContext {
            history: seeded_history,
            pending: Some(PendingCompact {
                head: raw_messages[..compact_head].to_vec(),
                head_id: (compact_head > 0).then(|| selected[compact_head - 1].id.clone()),
                conversation,
                preparation,
                covered,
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

/// 返回（首部原文轮数，摘要后原文起点，旧摘要状态）。
/// v2 检查点的首部边界按 head_id 定位；v1 没有该键，首部记 0，按旧语义回放。
fn checkpoint_prefix(
    turns: &[HistoryTurn],
    checkpoint: Option<&Checkpoint>,
) -> (usize, usize, Option<SummaryState>) {
    let Some(checkpoint) = checkpoint.filter(|item| !item.summary.trim().is_empty()) else {
        return (0, 0, None);
    };
    let Some(index) = turns
        .iter()
        .position(|turn| turn.id == checkpoint.covered_id)
    else {
        return (0, 0, None);
    };
    let head_end = if checkpoint.head_id.is_empty() {
        0
    } else {
        turns
            .iter()
            .position(|turn| turn.id == checkpoint.head_id)
            .filter(|&head| head <= index)
            .map_or(0, |head| head + 1)
    };
    let state = SummaryState {
        summary: checkpoint.summary.clone(),
        read_files: Vec::new(),
        modified_files: Vec::new(),
    };
    (head_end, index + 1, Some(state))
}

/// 首部原文保留的边界：至少留第一轮（会话的原始目标），其后逐轮累加到预算为止。
/// 首部与近期尾部一样不进摘要，关键结论不随反复重述漂移。
fn head_len(turns: &[HistoryTurn], asker: &str, runner: &str, budget: u64) -> usize {
    let mut tokens = 0u64;
    for (index, turn) in turns.iter().enumerate() {
        let turn_tokens = message_tokens(&turn_message(turn, asker, runner));
        if index > 0 && tokens.saturating_add(turn_tokens) > budget {
            return index;
        }
        tokens = tokens.saturating_add(turn_tokens);
    }
    turns.len()
}

fn messages_of(conversation: &Conversation) -> Vec<Message> {
    conversation
        .messages()
        .iter()
        .map(|message| (**message).clone())
        .collect()
}

fn summary_prompts(preparation: &CompactionPreparation) -> Result<SummaryPrompts, String> {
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

pub(super) async fn compact_with_gateway(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    prepared: &mut PreparedContext,
    checkpoint_dir: Option<&Path>,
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

async fn summarize_or_cancel(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    system: &str,
    user: &str,
) -> Result<String, String> {
    let messages = serde_json::json!([
        {"role": "system", "content": system},
        {"role": "user", "content": user},
    ]);
    let result = tokio::select! {
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
            return Err(STOPPED.into());
        }
        result = chat_completion(config, messages) => result,
    };
    let text = result.map_err(|error| match error {
        ModelError::InvalidConfiguration(text) => text,
        ModelError::GatewayTimedOut { phase, .. } => format!("网关超时：{phase}"),
        ModelError::HttpStatus(status) => format!("网关 HTTP {status}"),
        ModelError::InvalidResponse => "网关响应无效".into(),
        ModelError::ResponseTooLarge => "网关响应过大".into(),
    })?;
    if text.trim().is_empty() {
        return Err("摘要为空".into());
    }
    Ok(text)
}

fn apply_compact(
    prepared: &mut PreparedContext,
    summary: String,
    prefix: Option<String>,
    checkpoint_dir: Option<&Path>,
) -> bool {
    let Some(mut pending) = prepared.pending.take() else {
        return false;
    };
    if summary.trim().is_empty() {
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
    let mut history = pending.head;
    history.extend(messages_of(&pending.conversation));
    prepared.history = history;
    prepared.compacted = true;
    prepared.tokens_after = estimate_tokens_of_history(&prepared.history);
    if let Some((covered_id, covered_ts)) = pending.covered {
        if let Some(dir) = checkpoint_dir {
            let checkpoint = Checkpoint {
                version: CHECKPOINT_VERSION,
                history_key: pending.history_key.clone(),
                head_id: pending.head_id.unwrap_or_default(),
                covered_id,
                covered_ts,
                summary: merged,
                updated_at_ms: now_ms(),
            };
            match save_checkpoint(dir, &checkpoint) {
                Ok(()) => prepared.checkpoint_updated = true,
                Err(error) => eprintln!("{error}"),
            }
        }
    }
    true
}

fn estimate_tokens_of_history(history: &[Message]) -> u64 {
    history
        .iter()
        .map(message_tokens)
        .fold(0, u64::saturating_add)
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
    rec.event(&body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_budget_counts_unicode_characters_without_changing_token_weights() {
        assert_eq!(text_tokens_and_chars(r#"{"v":"abc"}"#), (3, 11));
        assert_eq!(text_tokens_and_chars("汉・𠀀🙂ab\\\""), (5, 8));
    }

    #[test]
    fn memory_settings_read_compaction_knobs_from_config() {
        let config = ChatConfig {
            context_window_tokens: 64_000,
            reserve_tokens: 8_000,
            keep_recent_tokens: 12_000,
            compact_at_tokens: 30_000,
            keep_head_tokens: 2_000,
            history_trim_at_tokens: 24_000,
            tool_result_head_chars: 300,
            ..ChatConfig::default()
        };
        let settings = MemorySettings::from_config(&config);
        assert_eq!(settings.context_window_tokens, 64_000);
        assert_eq!(settings.reserve_tokens, 8_000);
        assert_eq!(settings.keep_recent_tokens, 12_000);
        assert_eq!(settings.compact_at_tokens, 30_000);
        assert_eq!(settings.keep_head_tokens, 2_000);
        assert_eq!(settings.history_trim_at_tokens, 24_000);
        assert_eq!(settings.tool_result_head_chars, 300);

        let defaults = MemorySettings::from_config(&ChatConfig::default());
        assert_eq!(defaults.keep_head_tokens, DEFAULT_KEEP_HEAD_TOKENS);
        assert_eq!(
            defaults.history_trim_at_tokens,
            DEFAULT_HISTORY_TRIM_AT_TOKENS
        );
        assert_eq!(
            defaults.tool_result_head_chars,
            DEFAULT_TOOL_RESULT_HEAD_CHARS as usize
        );
    }

    #[test]
    fn follow_up_replay_preserves_history_and_checkpoint_boundary() {
        let turns = [
            ("old", "runner", "初步排查完了。"),
            ("ask", "user", "这个，你跟进结束了么？"),
            ("reply", "runner", "还要确认权限。"),
            ("recent", "user", "权限已经确认。"),
            ("current", "user", "那上一项还需要我拍板吗？"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, from, text))| HistoryTurn {
            id: id.into(),
            ts: index as u64,
            from: from.into(),
            text: text.into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
        let settings = MemorySettings {
            context_window_tokens: 4096,
            reserve_tokens: 512,
            keep_recent_tokens: 1,
            keep_head_tokens: 0,
            compact_at_tokens: 0,
            history_trim_at_tokens: DEFAULT_HISTORY_TRIM_AT_TOKENS,
            tool_result_head_chars: DEFAULT_TOOL_RESULT_HEAD_CHARS as usize,
        };
        let checkpoint = Checkpoint {
            version: 1,
            history_key: "room".into(),
            head_id: String::new(),
            covered_id: "old".into(),
            covered_ts: 0,
            summary: "已完成初步排查。".into(),
            updated_at_ms: 10,
        };
        let checkpoint_reads = std::cell::Cell::new(0);
        let plan = |settings, overflowed, checkpoint| {
            plan_context(
                settings,
                "规则A",
                text_tokens(r#"["lookup"]"#),
                &turns,
                &turns[4].text,
                "user",
                "runner",
                "room",
                || {
                    checkpoint_reads.set(checkpoint_reads.get() + 1);
                    checkpoint
                },
                overflowed,
            )
        };
        let raw = plan(settings, false, Some(&checkpoint));
        assert!(!raw.needs_compaction());
        assert_eq!(
            raw.history,
            [
                Message::assistant("初步排查完了。"),
                Message::user("这个，你跟进结束了么？"),
                Message::assistant("还要确认权限。"),
                Message::user("权限已经确认。"),
            ]
        );
        let fixed_tokens = 6 + turns[4].text.chars().count() as u64;
        assert_eq!(
            raw.tokens_before,
            fixed_tokens + estimate_tokens_of_history(&raw.history)
        );

        assert_eq!(checkpoint_reads.get(), 0);

        let without_checkpoint = plan(settings, true, None);
        assert_eq!(without_checkpoint.history, raw.history);
        assert_eq!(without_checkpoint.tokens_after, raw.tokens_before);

        let retry = plan(settings, true, Some(&checkpoint));
        assert!(retry.checkpoint_hit);
        assert_eq!(checkpoint_reads.get(), 2);
        assert_eq!(retry.tokens_before, raw.tokens_before);
        assert_eq!(
            retry.tokens_after,
            fixed_tokens + estimate_tokens_of_history(&retry.history)
        );

        let mut compacted = plan(
            MemorySettings {
                compact_at_tokens: 1,
                ..settings
            },
            false,
            Some(&checkpoint),
        );
        assert!(compacted.checkpoint_hit);
        assert_eq!(checkpoint_reads.get(), 3);
        let dir = std::env::temp_dir().join(format!(
            "rumi-replay-checkpoint-{}",
            rumi_core::protocol::nid()
        ));
        assert!(apply_compact(
            &mut compacted,
            "已跟进，仍待确认权限。".into(),
            None,
            Some(&dir),
        ));
        let saved = load_checkpoint(&dir, "room").unwrap();
        std::fs::remove_file(checkpoint_path(&dir, "room")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!((saved.covered_id.as_str(), saved.covered_ts), ("reply", 2));
        // 旧版检查点迁移：首部按预算重定（预算 0 也至少留第一轮），摘要只盖中间段。
        assert_eq!(saved.version, CHECKPOINT_VERSION);
        assert_eq!(saved.head_id, "old");
        assert_eq!(compacted.history.len(), 3);
        assert_eq!(compacted.history[0], Message::assistant("初步排查完了。"));
        assert!(message_text(&compacted.history[1]).contains("已跟进，仍待确认权限。"));
        assert_eq!(message_text(&compacted.history[2]), "权限已经确认。");
    }

    #[test]
    fn middle_only_summary_keeps_head_and_tail_verbatim() {
        let turns = [
            ("goal", "user", "目标：把压缩改成方案 B。"),
            ("decision", "runner", "结论：首尾保留原文。"),
            ("mid1", "user", "中间讨论一：这里是一段足够长的过程性讨论，用来占据中间段的篇幅。"),
            ("mid2", "runner", "中间讨论二：又一段足够长的过程性讨论，继续占据中间段的篇幅。"),
            ("tail", "user", "最近的问题。"),
            ("current", "user", "现在怎么办？"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, from, text))| HistoryTurn {
            id: id.into(),
            ts: index as u64,
            from: from.into(),
            text: text.into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
        let head_budget = message_tokens(&turn_message(&turns[0], "user", "runner"))
            + message_tokens(&turn_message(&turns[1], "user", "runner"));
        let settings = MemorySettings {
            context_window_tokens: 4096,
            reserve_tokens: 512,
            keep_recent_tokens: 1,
            keep_head_tokens: head_budget,
            compact_at_tokens: 1,
            history_trim_at_tokens: DEFAULT_HISTORY_TRIM_AT_TOKENS,
            tool_result_head_chars: DEFAULT_TOOL_RESULT_HEAD_CHARS as usize,
        };
        let dir = std::env::temp_dir().join(format!(
            "rumi-plan-b-checkpoint-{}",
            rumi_core::protocol::nid()
        ));
        let mut compacted = plan_context(
            settings,
            "规则A",
            0,
            &turns,
            &turns[5].text,
            "user",
            "runner",
            "room",
            || None,
            false,
        );
        assert!(compacted.needs_compaction());
        assert!(apply_compact(
            &mut compacted,
            "中间段摘要。".into(),
            None,
            Some(&dir),
        ));
        assert_eq!(compacted.history.len(), 4);
        assert_eq!(
            compacted.history[0],
            Message::user("目标：把压缩改成方案 B。")
        );
        assert_eq!(
            compacted.history[1],
            Message::assistant("结论：首尾保留原文。")
        );
        assert!(message_text(&compacted.history[2]).contains("中间段摘要。"));
        assert_eq!(compacted.history[3], Message::user("最近的问题。"));
        let saved = load_checkpoint(&dir, "room").unwrap();
        assert_eq!(saved.version, CHECKPOINT_VERSION);
        assert_eq!(saved.head_id, "decision");
        assert_eq!((saved.covered_id.as_str(), saved.covered_ts), ("mid2", 3));

        // 回放：首部原文＋摘要＋尾部原文，命中检查点且不再触发压缩。
        let fixed = text_tokens("规则A") + text_tokens(&turns[5].text);
        let replay_settings = MemorySettings {
            compact_at_tokens: fixed + estimate_tokens_of_history(&compacted.history),
            ..settings
        };
        let replay = plan_context(
            replay_settings,
            "规则A",
            0,
            &turns,
            &turns[5].text,
            "user",
            "runner",
            "room",
            || Some(&saved),
            false,
        );
        assert!(replay.checkpoint_hit);
        assert!(!replay.needs_compaction());
        assert_eq!(replay.history, compacted.history);

        // 再压一轮：首部边界沿用检查点，原文段跨压缩保持稳定。
        let mut more = turns[..5].to_vec();
        more.push(HistoryTurn {
            id: "tail2".into(),
            ts: 6,
            from: "user".into(),
            text: "最近的追问。".into(),
            ..Default::default()
        });
        more.push(HistoryTurn {
            id: "current2".into(),
            ts: 7,
            from: "user".into(),
            text: "继续推进。".into(),
            ..Default::default()
        });
        let mut again = plan_context(
            settings,
            "规则A",
            0,
            &more,
            &more[6].text,
            "user",
            "runner",
            "room",
            || Some(&saved),
            false,
        );
        assert!(again.checkpoint_hit);
        assert!(apply_compact(
            &mut again,
            "中间段摘要二。".into(),
            None,
            Some(&dir),
        ));
        assert_eq!(again.history.len(), 4);
        assert_eq!(again.history[0], compacted.history[0]);
        assert_eq!(again.history[1], compacted.history[1]);
        assert!(message_text(&again.history[2]).contains("中间段摘要二。"));
        assert_eq!(again.history[3], Message::user("最近的追问。"));
        let saved2 = load_checkpoint(&dir, "room").unwrap();
        assert_eq!(saved2.head_id, "decision");
        assert_eq!(saved2.covered_id, "tail");
        std::fs::remove_file(checkpoint_path(&dir, "room")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn legacy_checkpoint_without_head_id_loads_with_empty_head() {
        let raw = serde_json::json!({
            "version": 1,
            "history_key": "room",
            "covered_id": "old",
            "covered_ts": 0,
            "summary": "旧摘要。",
            "updated_at_ms": 1
        });
        let checkpoint: Checkpoint = serde_json::from_value(raw).unwrap();
        assert_eq!(checkpoint.head_id, "");
    }

    #[test]
    fn history_replay_decodes_only_the_selected_scope() {
        let data =
            std::env::temp_dir().join(format!("rumi-rig-history-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let hist = data.join("hist.json");
        let turn = |scope, text: &str| Hist::Msg {
            id: "previous".into(),
            scope,
            from: "smc".into(),
            to: (scope == Scope::Dm).then(|| "rumi".into()),
            text: text.into(),
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        };
        let room = serde_json::json!({
            "room": [turn(Scope::Room, "这个，你跟进结束了么？")],
            "dms": [{"a":"someone","b":"stranger","log":[{"unrelated":"invalid"}]}]
        });
        std::fs::write(&hist, room.to_string()).unwrap();
        let room_turns = load_turns(&hist, "room", "smc", "", "rumi");
        let dm = serde_json::json!({
            "room": [{"unrelated":"invalid"}],
            "dms": [
                {"a":"smc","b":"other","log":[{"unrelated":"invalid"}]},
                {"a":"rumi","b":"smc","log":[turn(Scope::Dm, "那上一项还需要我拍板吗？")]}
            ]
        });
        std::fs::write(&hist, dm.to_string()).unwrap();
        let dm_turns = load_turns(&hist, "dm", "smc", "rumi", "rumi");
        assert!(load_turns(&hist, "dm", "smc", "other", "rumi").is_empty());
        std::fs::remove_file(hist).unwrap();
        std::fs::remove_dir(data).unwrap();
        assert_eq!(room_turns.len(), 1);
        assert_eq!(room_turns[0].text, "这个，你跟进结束了么？");
        assert_eq!(dm_turns.len(), 1);
        assert_eq!(dm_turns[0].text, "那上一项还需要我拍板吗？");
    }

    #[test]
    fn checkpoint_can_be_replaced_and_read_back() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rig-checkpoint-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let mut checkpoint = Checkpoint {
            version: 1,
            history_key: "test".into(),
            head_id: String::new(),
            covered_id: "first".into(),
            covered_ts: 1,
            summary: "first summary".into(),
            updated_at_ms: 2,
        };
        save_checkpoint(&dir, &checkpoint).unwrap();
        checkpoint.covered_id = "second".into();
        checkpoint.summary = "replacement".into();
        save_checkpoint(&dir, &checkpoint).unwrap();
        assert_eq!(load_checkpoint(&dir, "test"), Some(checkpoint));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
