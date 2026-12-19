//! 对话气泡：名字、时间、思考态、空态、正文里的 @。

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::client::theme::Palette;
use crate::ledger::phase_name;
use crate::presentation::links::{DictLink, LinkKind};
use rumi_core::protocol::{hhmmss, same_agent, Phase, RUMI, STOPPED, TAG_RESULT};

use super::paint::{
    fit, link_cells, pad_spans, push_side, span_width, wrap_spans, wrap_spans_links_hanging,
    PROMPT,
};
use super::progress::TaskIndex;
use super::{visible, Bubble, Kind, UiState};

/// 别人的气泡右缘停在屏宽的 8/10，右边留 2/10。
/// 普通连发在五分钟内算一段；rumi 按任务归属连接，不限轮次和时间。
/// 连发用连接线接上，不用拐角分隔。一段只在尾行留一个右拐角。
/// 没出话时不画正文，也不画拐角。没定稿时不出钟点。
/// 有话之后，钟点跟在文案后面。没定稿仍不画拐角。
/// 当前动作和转圈只在底部任务池指示展示，不进入会话记录。
/// 半截和中途替换都会被终稿盖掉，先露再盖就是闪。
/// 带时间的新段前面空一行。
/// 系统行为单行、灰字：进入、离开、改名、授权、断线、收到消息；完成通知前置绿色 ✓。
/// 待决记录首行用黄色 ? 标记，续行保持原缩进。
/// 对话里的话不灰。跟 rumi 说的、rumi 说的，都是正常正文。
/// 执行器名（含 rumi）可点。点了往输入框补 @执行器，光标留在后面。
/// 一段定稿的尾巴有 ↩。点了把这段引用进输入框，不发送。
/// 报错还有 ⚠，点了丢给 rumi。三点菜单要点两次，这里不放。
const CLUSTER: u64 = 5 * 60 * 1000;
const AGENT_SEP: &str = " · ";

/// 缓存上限：一段一存，按行数预算淘汰（段数预算只防零行段堆积）。
/// 历史长过缓存时，每帧都会全量重建，比命中慢两个数量级——预算必须盖住典型长历史。
const CACHE_LIMIT: usize = 8192;
/// 行预算：约等于十万行历史常驻，超出的老段按先后淘汰。
const CACHE_LINES: usize = 100_000;

/// 一屏内容的布局：每段自己算一次折行，行高累计成前缀和。
/// 滚动时只需二分定位起点，只克隆视口里的那几段，不再重排整段历史。
pub(super) struct Transcript {
    /// 全部内容行数（含段间空行）。
    pub(super) total: usize,
    blocks: Vec<BlockRef>,
}

struct BlockRef {
    /// 本段首行的全局行号。
    start: usize,
    body: Arc<Block>,
}

impl BlockRef {
    fn end(&self) -> usize {
        self.start + self.body.lines.len()
    }
}

/// 一段渲染结果：行、可点区域（行号相对本段首行）。
#[derive(Default)]
struct Block {
    lines: Vec<Line<'static>>,
    ask: Vec<AskMark>,
    replies: Vec<ReplyMark>,
    names: Vec<NameMark>,
    notices: Vec<NoticeMark>,
    /// 正文里可点的任务号、笔记名（行号相对本段首行）。
    links: Vec<LinkMark>,
}

/// 视口里的内容：行已经裁好，可点区域带全局行号。
pub(super) struct Window {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) marks: Vec<AskMark>,
    pub(super) replies: Vec<ReplyMark>,
    pub(super) names: Vec<NameMark>,
    /// 折叠通知的可点区域（行号是全局行号）。
    pub(super) notices: Vec<NoticeMark>,
    /// 正文里可点的词条链接（行号是全局行号）。
    pub(super) links: Vec<LinkMark>,
}

impl Transcript {
    /// 取 `[start, start + height)` 这段内容，只克隆视口内的段。
    pub(super) fn window(&self, start: usize, height: usize) -> Window {
        let mut out = Window {
            lines: Vec::new(),
            marks: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
            links: Vec::new(),
        };
        if height == 0 || self.total == 0 {
            return out;
        }
        let start = start.min(self.total.saturating_sub(height));
        let end = (start + height).min(self.total);
        let first = self.blocks.partition_point(|block| block.end() <= start);
        if first >= self.blocks.len() {
            return out;
        }
        let mut lines = Vec::with_capacity((end - start).min(height) + 8);
        for block in &self.blocks[first..] {
            if block.start >= end {
                break;
            }
            // 只取落在视口内的那一段行：一段（一个气泡）可以上千行，
            // 整段 clone 再 drain 会让每帧开销跟气泡长度成正比，滚动就卡。
            let from = start.saturating_sub(block.start);
            let to = block.end().min(end) - block.start;
            lines.extend(block.body.lines[from..to].iter().cloned());
            for mark in &block.body.ask {
                let line = block.start + mark.line;
                if line >= start && line < end {
                    out.marks.push(AskMark {
                        line,
                        ..mark.clone()
                    });
                }
            }
            for mark in &block.body.replies {
                let line = block.start + mark.line;
                if line >= start && line < end {
                    out.replies.push(ReplyMark {
                        line,
                        ..mark.clone()
                    });
                }
            }
            for mark in &block.body.names {
                let line = block.start + mark.line;
                if line >= start && line < end {
                    out.names.push(NameMark {
                        line,
                        ..mark.clone()
                    });
                }
            }
            for mark in &block.body.notices {
                let line = block.start + mark.line;
                if line >= start && line < end {
                    out.notices.push(NoticeMark {
                        line,
                        ..mark.clone()
                    });
                }
            }
            for mark in &block.body.links {
                let line = block.start + mark.line;
                if line >= start && line < end {
                    out.links.push(LinkMark {
                        line,
                        ..mark.clone()
                    });
                }
            }
        }
        lines.truncate(end - start);
        out.lines = lines;
        out
    }
}

/// 段落缓存。键是内容签名：只有正文、宽度、调色板、词条库这些真变了才重算。
pub(super) struct Cache {
    inner: RefCell<CacheInner>,
}

struct CacheInner {
    map: HashMap<u64, (Arc<Block>, u64)>,
    order: VecDeque<(u64, u64)>,
    seq: u64,
    lines: usize,
    hits: u64,
    misses: u64,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            inner: RefCell::new(CacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                seq: 0,
                lines: 0,
                hits: 0,
                misses: 0,
            }),
        }
    }
}

impl Cache {
    fn body(&self, key: u64, build: impl FnOnce() -> Block) -> Arc<Block> {
        if let Some(body) = self.hit(key) {
            return body;
        }
        let body = Arc::new(build());
        let mut inner = self.inner.borrow_mut();
        inner.seq += 1;
        let seq = inner.seq;
        if let Some((old, _)) = inner.map.insert(key, (Arc::clone(&body), seq)) {
            inner.lines -= old.lines.len();
        } else {
            inner.order.push_back((key, seq));
        }
        inner.lines += body.lines.len();
        while inner.map.len() > CACHE_LIMIT || inner.lines > CACHE_LINES {
            let Some((old, old_seq)) = inner.order.pop_front() else {
                break;
            };
            if inner.map.get(&old).is_some_and(|(_, seq)| *seq == old_seq) {
                if let Some((body, _)) = inner.map.remove(&old) {
                    inner.lines -= body.lines.len();
                }
            }
        }
        body
    }

    fn hit(&self, key: u64) -> Option<Arc<Block>> {
        let mut inner = self.inner.borrow_mut();
        match inner.map.get(&key) {
            Some((body, _)) => {
                let body = Arc::clone(body);
                inner.hits += 1;
                Some(body)
            }
            None => {
                inner.misses += 1;
                None
            }
        }
    }
}

struct Builder<'a> {
    cache: &'a Cache,
    blocks: Vec<BlockRef>,
    total: usize,
    /// 影响全部正文的量（调色板、名字、在线名单、词条库），混进每个签名。
    global: u64,
    blank: Arc<Block>,
}

impl<'a> Builder<'a> {
    fn new(cache: &'a Cache, global: u64) -> Self {
        Self {
            cache,
            blocks: Vec::new(),
            total: 0,
            global,
            blank: Arc::new(Block {
                lines: vec![Line::from("")],
                ask: Vec::new(),
                replies: Vec::new(),
                names: Vec::new(),
                notices: Vec::new(),
                links: Vec::new(),
            }),
        }
    }

    fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    fn blank(&mut self) {
        let body = Arc::clone(&self.blank);
        self.put(body);
    }

    fn push(&mut self, key: u64, build: impl FnOnce() -> Block) {
        let body = self.cache.body(key ^ self.global, build);
        self.put(body);
    }

    fn put(&mut self, body: Arc<Block>) {
        let start = self.total;
        self.total += body.lines.len();
        self.blocks.push(BlockRef { start, body });
    }

    fn finish(self) -> Transcript {
        Transcript {
            total: self.total,
            blocks: self.blocks,
        }
    }
}

/// 调色板、自己的名字、在线名单、词条库变了，所有正文都得重画。
fn global_key(ui: &UiState, check: &RefCheck<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    format!("{:?}", ui.palette).hash(&mut hasher);
    ui.name.hash(&mut hasher);
    ui.peers.hash(&mut hasher);
    ui.dictionary.fingerprint().hash(&mut hasher);
    let mut cron_names: Vec<&str> = ui
        .cron_items
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    cron_names.sort_unstable();
    cron_names.hash(&mut hasher);
    check.hash_known_refs(&mut hasher);
    // 行内链接开关会影响正文里的可点词条，关掉与开着必须分开缓存。
    ui.note_links.hash(&mut hasher);
    hasher.finish()
}

fn kind_tag(kind: Kind) -> u8 {
    match kind {
        Kind::Human => 0,
        Kind::Llm => 1,
        Kind::Sys => 2,
    }
}

fn signature(hash: impl FnOnce(&mut DefaultHasher)) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone)]
pub(super) struct AskMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub text: String,
}

#[derive(Clone)]
pub(super) struct ReplyMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub text: String,
}

#[derive(Clone)]
pub(super) struct NoticeMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub key: u64,
}

#[derive(Clone)]
pub(super) struct NameMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub name: String,
}

/// 正文里一个可点词条：任务号、笔记全名、网址都走这一条路。
#[derive(Clone)]
pub(super) struct LinkMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub link: DictLink,
}

struct NameChip {
    name: String,
    at: usize,
    w: usize,
}

const ASK: &str = "⚠";

pub(super) fn layout(ui: &UiState, width: u16) -> Transcript {
    let cols = width as usize;
    let index = TaskIndex::new(ui);
    let latest = super::activity::latest_dialogue(ui);
    let shown: Vec<&Bubble> = ui
        .bubbles
        .iter()
        .filter(|b| {
            visible(b)
                && !super::progress::quiet(ui, &index, b)
                && super::activity::show_process(ui, b, latest)
        })
        .collect();
    let topics: Vec<_> = shown.iter().map(|b| task_topic(&index, b)).collect();
    let mut links = vec![(false, false); shown.len()];
    let mut last = std::collections::HashMap::new();
    for (at, topic) in topics.iter().enumerate() {
        if let Some(topic) = topic {
            if let Some(previous) = last.insert(*topic, at) {
                links[at].0 = true;
                links[previous].1 = true;
            }
        }
    }
    let mut check = RefCheck::new(ui);
    let mut builder = Builder::new(&ui.transcript_cache, global_key(ui, &check));
    // 同一张卡的回灌只留一个容器：先按组收齐位次，再只在最后一次出现处落一行。
    let mut groups: HashMap<u64, Vec<usize>> = HashMap::new();
    for (at, bubble) in shown.iter().enumerate() {
        if is_notice(ui, &index, bubble) {
            groups
                .entry(notice_key(&index, bubble))
                .or_default()
                .push(at);
        }
    }
    let mut i = 0;
    let mut prev_record = false;
    while i < shown.len() {
        if is_notice(ui, &index, shown[i]) {
            let key = notice_key(&index, shown[i]);
            let slots = groups.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            // 不是这组的落点：正文已经并进去了，这里不再占一行。
            if slots.last().copied() != Some(i) {
                i += 1;
                continue;
            }
            let group: Vec<&Bubble> = slots.iter().map(|at| shown[*at]).collect();
            if !ui.show_tool_details && !notice_is_terminal_or_anomaly(&index, &group) {
                i += 1;
                continue;
            }
            if !builder.is_empty() && !prev_record {
                builder.blank();
            }
            let open = ui.notice_open.contains(&key);
            builder.push(notice_cache_key(&index, &group, cols, open), || {
                render_notice(ui, &index, &group, cols, open)
            });
            push_turn_details(ui, &mut builder, &group, cols);
            prev_record = true;
            i += 1;
            continue;
        }
        if is_record(shown[i]) {
            if !builder.is_empty() && !prev_record {
                builder.blank();
            }
            let bubble = shown[i];
            builder.push(record_key(bubble, cols, false), || {
                render_record(ui, bubble, cols, false)
            });
            prev_record = true;
            i += 1;
            continue;
        }
        prev_record = false;
        let mut j = i + 1;
        while j < shown.len()
            && match (topics[j - 1], topics[j]) {
                (Some(a), Some(b)) => a == b,
                _ => {
                    !rumi_core::protocol::is_rumi(&shown[j - 1].from)
                        && !rumi_core::protocol::is_rumi(&shown[j].from)
                        && same_turn(shown[j - 1], shown[j])
                }
            }
        {
            j += 1;
        }
        let mine = user_side(ui, shown[i]);
        let cap = if mine {
            bubble_cap(cols)
        } else {
            peer_cap(cols)
        };
        let group = &shown[i..j];
        let has_body = group
            .iter()
            .any(|bubble| speech_settled(bubble.phase) && !bubble.text.trim().is_empty());
        let has_details =
            ui.show_tool_details && group.iter().any(|bubble| bubble.details.is_some());
        if !has_body && !has_details {
            i = j;
            continue;
        }
        if !builder.is_empty() {
            builder.blank();
        }
        let linked = (links[i].0, links[j - 1].1);
        if has_body {
            builder.push(bubble_key(&index, group, cols, cap, mine, linked), || {
                render_bubble(ui, &index, group, cols, mine, linked, &mut check)
            });
        }
        push_turn_details(ui, &mut builder, group, cols);
        i = j;
    }
    if builder.is_empty() {
        let empty = "  还没有话。回车发送，@执行器 派单。";
        let style = Style::default().fg(ui.palette.dim);
        builder.push(signature(|h| empty.hash(h)), move || Block {
            lines: vec![Line::from(Span::styled(empty, style))],
            ask: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
            links: Vec::new(),
        });
    }
    builder.finish()
}

pub(super) fn turn_details_key(bubble: &Bubble) -> Option<u64> {
    let job = bubble.job_id.as_deref()?;
    bubble.details.as_ref()?;
    Some(signature(|h| ("turn-details", job).hash(h)))
}

fn push_turn_details(ui: &UiState, builder: &mut Builder<'_>, group: &[&Bubble], cols: usize) {
    if !ui.show_tool_details {
        return;
    }
    for bubble in group {
        let (Some(key), Some(details)) = (turn_details_key(bubble), bubble.details.as_ref()) else {
            continue;
        };
        let open = ui.notice_open.contains(&key);
        let cache = signature(|h| (key, open, cols, details).hash(h));
        builder.push(cache, || {
            let mut lines = Vec::new();
            let style = Style::default().fg(ui.palette.dim);
            let pad = UnicodeWidthStr::width(PROMPT);
            let arrow = if open { "▾" } else { "▸" };
            let count = details.tool_actions.len();
            let heading = if count == 0 {
                "本轮详情".to_string()
            } else {
                format!("工具详情（最近 {count} 条）")
            };
            notice_row(
                &mut lines,
                format!("{arrow} {heading}"),
                style,
                pad,
                cols.saturating_sub(pad),
            );
            let heading_rows = lines.len();
            if open {
                let pad = pad + 2;
                let width = cols.saturating_sub(pad);
                if let Some(stats) = details.stats {
                    notice_row(&mut lines, stats.suffix(), style, pad, width);
                }
                for action in &details.tool_actions {
                    notice_row(&mut lines, action.clone(), style, pad, width);
                }
            }
            Block {
                lines,
                notices: (0..heading_rows)
                    .map(|line| NoticeMark {
                        line,
                        col: 0,
                        w: cols as u16,
                        key,
                    })
                    .collect(),
                ..Block::default()
            }
        });
    }
}

/// 一段系统记录的签名：正文、钟点、阶段、前缀标记、宽度。
fn record_key(b: &Bubble, cols: usize, pending: bool) -> u64 {
    signature(|h| {
        cols.hash(h);
        pending.hash(h);
        b.text.hash(h);
        b.ts.hash(h);
        phase_name(b.phase).hash(h);
    })
}

/// 一段气泡的签名：参与渲染的每个量都算进去，漏一个就会串缓存。
/// 停止标题取自任务快照，单独计入。
fn bubble_key(
    index: &TaskIndex,
    group: &[&Bubble],
    cols: usize,
    cap: usize,
    mine: bool,
    linked: (bool, bool),
) -> u64 {
    signature(|h| {
        cols.hash(h);
        cap.hash(h);
        mine.hash(h);
        linked.hash(h);
        group.len().hash(h);
        for b in group {
            kind_tag(b.kind).hash(h);
            b.from.hash(h);
            phase_name(b.phase).hash(h);
            b.ts.hash(h);
            b.text.hash(h);
            if b.phase == Phase::Error && b.text == STOPPED {
                match index.task_of(b) {
                    Some(task) => {
                        true.hash(h);
                        task.title.hash(h);
                        task.id.hash(h);
                    }
                    None => {
                        false.hash(h);
                        b.job_id.hash(h);
                    }
                }
            }
        }
    })
}

fn task_topic<'a>(index: &TaskIndex<'a>, b: &Bubble) -> Option<&'a str> {
    if b.kind == Kind::Human || !rumi_core::protocol::is_rumi(&b.from) || is_record(b) {
        return None;
    }
    index.task_of(b).map(|task| task.id.as_str())
}

fn same_turn(a: &Bubble, b: &Bubble) -> bool {
    if is_record(a) || is_record(b) {
        return false;
    }
    a.from == b.from
        && a.kind == b.kind
        && (a.kind != Kind::Llm || a.job_id == b.job_id)
        && a.scope == b.scope
        && a.peer == b.peer
        && a.ts.abs_diff(b.ts) <= CLUSTER
}

/// 用户侧的话：本机这席，或同一用户从别的设备（别的席位名，如 `smc`）发来的人话。
/// 别席发来的只有不带标记、且发送者不是执行器时才算用户；执行器通知与 rumi 不算。
fn user_side(ui: &UiState, b: &Bubble) -> bool {
    if b.kind != Kind::Human {
        return false;
    }
    if same_agent(&b.from, &ui.name) {
        return true;
    }
    if !b.tag.is_empty() || rumi_core::protocol::is_rumi(&b.from) {
        return false;
    }
    let agent = b.from.rsplit('/').next().unwrap_or(&b.from);
    !ui.agents.iter().any(|known| same_agent(known, agent))
}

/// 系统行为不进气泡。对话，包括存在 Sys 里的 rumi 回话，仍是气泡。
fn is_record(b: &Bubble) -> bool {
    b.kind == Kind::Sys
        && (b.phase == Phase::Accepted || system_action(&b.text) || stop_record(&b.text))
}

/// `{name} 进入` / `{name} 离开` / `{name} 离开: …`，以及改名、授权、断线、收到消息。
/// 跟 rumi 对话的原话不是。
fn system_action(text: &str) -> bool {
    let t = text.trim();
    if presence_tail(t) {
        return true;
    }
    if t.strip_prefix("从 ")
        .and_then(|s| s.split_once(" 收到："))
        .is_some_and(|(source, _)| rumi_core::protocol::valid_source(source))
    {
        return true;
    }
    t.contains(" 改名为 ")
        || t.starts_with("已授权 ")
        || t.starts_with("已收回 ")
        || t == "rumi 的工作空间不在线"
        || t.starts_with("连接断了")
        || t.starts_with("hub 重启（")
        || t.starts_with("本机 hub 未在运行")
        || t.starts_with("断线任务")
        || t.starts_with("已重连")
        || t.contains("两段都在跑，这句先排队")
        // 排队提示与席位合并：常规系统事件，按单行灰字记，不当对话气泡。
        || t.starts_with("这条消息已排入 ")
        || merged_seat(t)
}

/// `{旧名} 已合并到 {新名}`：单行、名字里没有空白。
fn merged_seat(text: &str) -> bool {
    text.split_once(" 已合并到 ").is_some_and(|(old, new)| {
        !old.is_empty()
            && !new.is_empty()
            && !old.contains(char::is_whitespace)
            && !new.contains(char::is_whitespace)
    })
}

fn presence_tail(text: &str) -> bool {
    let Some((name, tail)) = text.split_once(' ') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let verb = tail.split('（').next().unwrap_or(tail);
    verb == "进入" || verb == "离开" || verb.starts_with("离开:")
}

/// 通知归到哪个容器：先认卡号，再按 job 反查它属于哪张卡，都没有才自成一条。
/// 键只看身份不看时间，所以同一张卡的每次回灌都落进同一个容器，跨卡不合并。
fn notice_group(index: &TaskIndex<'_>, b: &Bubble) -> (u8, String) {
    if !b.task_id.is_empty() {
        return (0, b.task_id.clone());
    }
    if let Some(task) = index.task_of(b) {
        return (0, task.id.clone());
    }
    let legacy = rumi_core::protocol::legacy_task_id(notice_body(b));
    if !legacy.is_empty() {
        return (0, legacy);
    }
    if let Some(job) = b.job_id.as_deref().filter(|job| !job.is_empty()) {
        return (1, job.to_string());
    }
    (2, format!("{}\u{1}{}", b.from, b.text))
}

/// 通知的稳定键：同一张卡只有一个键，重复渲染与展开状态都对得上。
pub(super) fn notice_key(index: &TaskIndex<'_>, b: &Bubble) -> u64 {
    let (kind, key) = notice_group(index, b);
    signature(|h| {
        kind.hash(h);
        key.hash(h);
    })
}

fn notice_cache_key(index: &TaskIndex<'_>, group: &[&Bubble], cols: usize, open: bool) -> u64 {
    signature(|h| {
        cols.hash(h);
        open.hash(h);
        group.len().hash(h);
        let mut card_id = String::new();
        for b in group {
            b.tag.hash(h);
            b.task_id.hash(h);
            b.text.hash(h);
            b.ts.hash(h);
            b.from.hash(h);
            phase_name(b.phase).hash(h);
            let card = notice_card(index, b);
            if card_id.is_empty() && !card.is_empty() {
                card_id = card.clone();
            }
            card.hash(h);
        }
        if let Some(task) = index.card(&card_id) {
            task.await_owner.hash(h);
            task.title.hash(h);
            task.status.hash(h);
        } else {
            false.hash(h);
        }
    })
}

/// 标记过的通知：任务派发、建卡回报、任务结果回灌，默认收成一行。
/// 点一下展开：同一张卡的回灌按时间追加在同一处，不再各起一条。
pub(super) fn is_notice(ui: &UiState, index: &TaskIndex<'_>, b: &Bubble) -> bool {
    if matches!(
        b.tag.as_str(),
        rumi_core::protocol::TAG_EXECUTOR_SESSION | rumi_core::protocol::TAG_SESSION_PROGRESS
    ) {
        return false;
    }
    // 任务结果回灌：卡上的结论进通知，不占对话气泡。聊天 lane 的原话不是通知。
    if b.kind == Kind::Llm {
        // 卡收尾回到对话的结论行：作为对话里看得见的结果展示，不折成通知。
        if b.tag == TAG_RESULT && b.phase == Phase::Done {
            return false;
        }
        return task_result(index, b) || routine_receipt(b);
    }
    // 事件特征优先于身份：带设备路由头的自动化消息剥掉前缀就认得出事件，
    // 直接画事件行，不再过 `is_rumi` 的人机二分（`from` 落在「人」侧也一样）。
    if relayed(b) && !rumi_core::protocol::legacy_tag(&b.text).is_empty() {
        return true;
    }
    // 建卡派发是替你发起的：`from` 是你，话不是你写的，折成一行更不打扰。
    if b.tag == rumi_core::protocol::TAG_RELAY {
        return true;
    }
    // 指派真建了卡（有卡号）时，`from` 就是发起人也照样折：这一行是派发，
    // 不是闲聊，要和同卡的结果回灌收在同一个容器里。无卡号的仍按人机二分走气泡。
    if b.tag == rumi_core::protocol::TAG_ASSIGN && !b.task_id.is_empty() {
        return true;
    }
    // 自己说的话不折：那是这轮对话本身，不是别人发来的通知。
    // 身份按结构比：`*/<device>/<agent>` 与裸 `<agent>` 是同一个人。
    if !ui.name.is_empty() && same_agent(&b.from, &ui.name) {
        return false;
    }
    if user_side(ui, b) {
        return false;
    }
    // 指派只在真建了卡（有卡号）时折；卡号还挂着 job 号的旧记录不折。
    if b.tag == rumi_core::protocol::TAG_ASSIGN {
        return !b.task_id.is_empty();
    }
    if !b.tag.is_empty() {
        return true;
    }
    // 旧记录没有 tag：只对系统记录按前缀回退，别把人的话认成通知。
    b.kind == Kind::Sys && !rumi_core::protocol::legacy_tag(&b.text).is_empty()
}

/// 正文顶着设备目标？两条件同时成立才算：形如设备目标、剥完仍认得事件特征。
/// 用户手打、正文里恰好含 `*/` 的话剥不动。
fn relayed(b: &Bubble) -> bool {
    rumi_core::protocol::strip_relay_prefix(&b.text).len() != b.text.trim().len()
}

/// 常规回执：停止提示、只报建卡的短回执、后台只读复核已排队。失败与未结案不在此列，仍留在气泡里。
fn routine_receipt(b: &Bubble) -> bool {
    let t = b.text.trim();
    // 只折裸「已停止」。「已停止：卡号｜失败摘要」是终态失败回报，留在气泡里标红。
    if t == rumi_core::protocol::STOPPED {
        return true;
    }
    if t.starts_with("任务 ") && t.contains("已收到回执，自动只读复核已排队") {
        return true;
    }
    t.starts_with("任务回执：本轮建卡 ") && !t.contains('\n')
}

/// 这一条是不是某张卡的回灌结论：认得出卡、且这轮不是聊天 lane。
/// 终态（完成、异常）都算：一轮任务只对这两种留一行。
///
/// 新记录由写入端带上 `result` 标记与卡号，判据到此为止；反查 job 只服务没有标记的旧记录。
fn task_result(index: &TaskIndex<'_>, b: &Bubble) -> bool {
    if !matches!(b.phase, Phase::Done | Phase::Error) || b.text.trim().is_empty() {
        return false;
    }
    let Some(job) = b.job_id.as_deref().filter(|job| !job.is_empty()) else {
        return false;
    };
    if index.chat_live(job) {
        return false;
    }
    if b.tag == TAG_RESULT {
        return true;
    }
    index.task_of(b).is_some()
}

/// 默认只冒泡任务交付结果、待拍板或异常/失联/失败，静默中间派单与建卡过程。
fn notice_is_terminal_or_anomaly(index: &TaskIndex<'_>, group: &[&Bubble]) -> bool {
    if group.iter().any(|b| {
        let card = notice_card(index, b);
        !card.is_empty() && index.card(&card).is_some_and(|task| task.await_owner)
    }) {
        return true;
    }
    group.iter().any(|b| {
        if b.phase == Phase::Error {
            return true;
        }
        if b.tag == TAG_RESULT || task_result(index, b) {
            return true;
        }
        let body = notice_body(b);
        body.contains("执行端失联")
            || body.contains("进程已不在")
            || body.contains("客户端断线")
            || body.contains("未自动排队")
            || body.contains("失败")
            || body.contains("异常")
    })
}

fn notice_tag(b: &Bubble) -> &str {
    if b.tag.is_empty() {
        rumi_core::protocol::legacy_tag(notice_body(b))
    } else {
        b.tag.as_str()
    }
}

/// 卡号：先卡上字段，再按 job 反查，最后从旧记录正文里认。
pub(super) fn notice_card(index: &TaskIndex<'_>, b: &Bubble) -> String {
    if !b.task_id.is_empty() {
        return b.task_id.clone();
    }
    if let Some(task) = index.task_of(b) {
        return task.id.clone();
    }
    rumi_core::protocol::legacy_task_id(notice_body(b))
}

/// 卡名：通知行要带标题，光有卡号认不出是哪件事。
fn notice_title(index: &TaskIndex<'_>, card: &str) -> Option<String> {
    let title = index.card(card)?.title.trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// 通知正文：去掉行首的设备目标与 @执行者，那只是路由，不是内容。
fn notice_body(b: &Bubble) -> &str {
    let text = strip_mention(b.text.trim());
    rumi_core::protocol::strip_relay_prefix(text).trim()
}

/// 行首 @执行者：那是路由不是内容。
fn strip_mention(text: &str) -> &str {
    match text.strip_prefix('@').and_then(|rest| rest.split_once(' ')) {
        Some((name, rest)) if !name.is_empty() && !rest.trim().is_empty() => rest.trim(),
        _ => text.trim(),
    }
}

/// 被剥掉的设备段只留末段短名，放次行；主行不留地址串。
fn notice_device(b: &Bubble) -> &str {
    let text = strip_mention(b.text.trim());
    if rumi_core::protocol::strip_relay_prefix(text).len() == text.len() {
        return "";
    }
    let head = text.split(['：', ':']).next().unwrap_or("").trim();
    head.rsplit('/').next().unwrap_or("").trim()
}

/// 起首符即方向，三类只在这里判一次，别处不再各判一套。
fn notice_mark(tag: &str) -> &'static str {
    match tag {
        rumi_core::protocol::TAG_RELAY | rumi_core::protocol::TAG_DISPATCH => "←",
        rumi_core::protocol::TAG_ASSIGN => "↳",
        // 追问是往里加一条要求，方向与派发相反；两格宽，与 `←` 对齐同一列；入向用 `<<`。
        rumi_core::protocol::TAG_FOLLOWUP => "<<",
        _ => "→",
    }
}

/// 类别词不进折叠行首，下沉到展开后的次行首段，语义不丢。
fn notice_label(tag: &str) -> &'static str {
    match tag {
        rumi_core::protocol::TAG_RELAY | rumi_core::protocol::TAG_DISPATCH => "派发",
        rumi_core::protocol::TAG_ASSIGN => "指派",
        rumi_core::protocol::TAG_FOLLOWUP => "追问",
        _ => "任务",
    }
}

/// 追问回执：只作一行通知显示，不登记命中区、不接展开控件（定案）。
pub(super) fn followup_notice(b: &Bubble) -> bool {
    notice_tag(b) == rumi_core::protocol::TAG_FOLLOWUP
}

/// 折叠行里的摘要：取首行，超宽截断。
fn notice_brief(text: &str, max: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("").trim();
    if UnicodeWidthStr::width(line) <= max || max == 0 {
        return line.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in line.chars() {
        let w = UnicodeWidthStr::width(ch.to_string().as_str());
        if used + w > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// 通知行的统一出口：首行缩进由 `PROMPT` 定，续行保持同一缩进。
fn notice_row(
    lines: &mut Vec<Line<'static>>,
    text: String,
    style: Style,
    pad: usize,
    width: usize,
) {
    notice_row_spans(lines, vec![Span::styled(text, style)], pad, width);
}

/// 同上，但整行由调用方给 span：首行起首记号要单独上色，正文仍一片 dim。
fn notice_row_spans(
    lines: &mut Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    pad: usize,
    width: usize,
) {
    for row in wrap_spans(spans.clone(), width.max(1)) {
        let mut out = vec![Span::raw(" ".repeat(pad))];
        out.extend(row);
        lines.push(Line::from(out));
    }
}

/// 把通知文本里命中的 cron 名挂成可点链接；已带链接的 span 保持原链接。
fn notice_with_cron_links(
    ui: &UiState,
    items: Vec<(Span<'static>, Option<DictLink>)>,
) -> (Vec<Span<'static>>, Vec<Option<DictLink>>) {
    let mut names: Vec<&str> = ui
        .cron_items
        .iter()
        .map(|item| item.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let mut out_spans = Vec::new();
    let mut out_links = Vec::new();
    for (span, link) in items {
        let style = span.style;
        let text = span.content.into_owned();
        if link.is_some() {
            out_spans.push(Span::styled(text, style));
            out_links.push(link);
            continue;
        }
        let mut i = 0;
        let mut plain = 0;
        let mut push = |slice: &str, style: Style, link: Option<DictLink>| {
            if slice.is_empty() {
                return;
            }
            out_spans.push(Span::styled(slice.to_string(), style));
            out_links.push(link);
        };
        while i < text.len() {
            if let Some(name) = names.iter().copied().find(|name| text[i..].starts_with(name)) {
                let end = i + name.len();
                push(&text[plain..i], style, None);
                push(
                    &text[i..end],
                    style.add_modifier(Modifier::UNDERLINED),
                    Some(DictLink {
                        kind: LinkKind::Cron,
                        target: name.to_string(),
                    }),
                );
                i = end;
                plain = end;
                continue;
            }
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
        push(&text[plain..], style, None);
    }
    if out_spans.is_empty() {
        out_spans.push(Span::raw(String::new()));
        out_links.push(None);
    }
    (out_spans, out_links)
}

fn notice_row_linked(
    ui: &UiState,
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<LinkMark>,
    text: String,
    style: Style,
    pad: usize,
    width: usize,
) {
    notice_row_spans_linked(
        ui,
        lines,
        links,
        vec![Span::styled(text, style)],
        pad,
        width,
    );
}

fn notice_row_spans_linked(
    ui: &UiState,
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<LinkMark>,
    spans: Vec<Span<'static>>,
    pad: usize,
    width: usize,
) {
    let items = spans.into_iter().map(|span| (span, None)).collect();
    notice_row_items_linked(ui, lines, links, items, pad, width);
}

fn notice_row_items_linked(
    ui: &UiState,
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<LinkMark>,
    items: Vec<(Span<'static>, Option<DictLink>)>,
    pad: usize,
    width: usize,
) {
    let (spans, row_links) = notice_with_cron_links(ui, items);
    for row in wrap_spans_links_hanging(spans, row_links, width.max(1), 0) {
        let cells = link_cells(&row);
        let mut out = Vec::with_capacity(row.spans.len() + 1);
        out.push(Span::raw(" ".repeat(pad)));
        out.extend(row.spans);
        lines.push(Line::from(out));
        remember_links(links, lines, pad, cells);
    }
}

/// 起首记号的颜色：结果回来了用绿色，与既有勾号同色；其余仍 dim，方向靠字形表达。
fn notice_mark_style(ui: &UiState, tag: &str) -> Style {
    match tag {
        rumi_core::protocol::TAG_RESULT => Style::default().fg(ui.palette.online),
        _ => Style::default().fg(ui.palette.dim),
    }
}

/// 首行前两段：记号一段、其后前缀一段（前缀可为空）。
fn notice_prefix_items(
    mark: &str,
    prefix: &str,
    mark_style: Style,
    style: Style,
) -> Vec<(Span<'static>, Option<DictLink>)> {
    let mut items = vec![(Span::styled(mark.to_string(), mark_style), None)];
    if !prefix.is_empty() {
        items.push((Span::styled(prefix.to_string(), style), None));
    }
    items
}

fn render_notice(
    ui: &UiState,
    index: &TaskIndex<'_>,
    group: &[&Bubble],
    cols: usize,
    open: bool,
) -> Block {
    let style = Style::default().fg(ui.palette.dim);
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = cols.saturating_sub(indent).max(1);
    let count = group.len();
    let newest = group.last().map(|b| b.ts).unwrap_or(0);
    let card = group
        .iter()
        .map(|b| notice_card(index, b))
        .find(|card| !card.is_empty())
        .unwrap_or_default();
    let title = notice_title(index, &card)
        .or_else(|| group.last().map(|b| notice_brief(notice_body(b), 80)))
        .unwrap_or_default();
    let card_task = index.card(&card);
    let pending = card_task.is_some_and(|task| task.await_owner);
    // 标题挂卡链接；cron 名优先由既有 cron 链接路径处理，避免抢掉定时任务跳转。
    let title_link = if card_task.is_some()
        && !title.is_empty()
        && !ui.cron_items.iter().any(|item| item.name == title)
    {
        Some(DictLink {
            kind: LinkKind::Task,
            target: card.clone(),
        })
    } else {
        None
    };
    let title_style = if title_link.is_some() {
        style.add_modifier(Modifier::UNDERLINED)
    } else {
        style
    };
    let decision_style = super::status::decision_style(ui);
    // 方向按最新一次事件算：先派出去，回来结论，一轮就这两头。
    let tag = group.last().map(|b| notice_tag(b)).unwrap_or("");
    let mark = notice_mark(tag);
    let mark_style = notice_mark_style(ui, tag);
    let label = notice_label(tag);
    let device = group
        .iter()
        .map(|b| notice_device(b))
        .find(|name| !name.is_empty())
        .unwrap_or("");
    // 追问回执形态是定案：`<< 追问 <卡名>`，不带钟点也不带次数。
    let followup = tag == rumi_core::protocol::TAG_FOLLOWUP;
    let mut lines = Vec::new();
    let mut links = Vec::new();
    // 折叠行只以箭头起首，图标已表意；类别词并进展开后的首行——追问是例外，
    // 它认的是「往里加了一条要求」这件事本身，两格箭头不足以表意，类别词留在头里。
    let prefix = if followup {
        format!(" {label} ")
    } else {
        " ".to_string()
    };
    // 次数只在真重复时出现，一次就只说一次；裸卡号不再出现在通知行里。
    let mut tail = String::new();
    if pending {
        tail.push_str(" · 待拍板");
    }
    if !followup {
        tail.push_str(&format!(" · {}", hhmmss(newest)));
        if count > 1 {
            tail.push_str(&format!(" · 已更新 {count} 次"));
        }
    }
    if open {
        // 展开：标题与卡信息（类别、待拍板、钟点、设备、次数）收在同一行；
        // 正文按时间追在后面。
        let mut items = notice_prefix_items(mark, &prefix, mark_style, style);
        items.push((Span::styled(title.clone(), title_style), title_link.clone()));
        if pending {
            items.push((Span::styled(" · 待拍板".to_string(), decision_style), None));
        }
        if !followup {
            items.push((Span::styled(format!(" · {label}"), style), None));
        }
        items.push((Span::styled(format!(" · {}", hhmmss(newest)), style), None));
        if !device.is_empty() {
            items.push((Span::styled(format!(" · {device}"), style), None));
        }
        if count > 1 {
            items.push((Span::styled(format!(" · 共 {count} 次"), style), None));
        }
        notice_row_items_linked(ui, &mut lines, &mut links, items, indent, wrap_w);
        let body_pad = indent + 2;
        let body_w = wrap_w.saturating_sub(2);
        for (at, bubble) in group.iter().enumerate() {
            if at > 0 {
                notice_row_linked(
                    ui,
                    &mut lines,
                    &mut links,
                    String::new(),
                    style,
                    body_pad,
                    body_w,
                );
            }
            notice_row_linked(
                ui,
                &mut lines,
                &mut links,
                format!("{} ·", hhmmss(bubble.ts)),
                style,
                body_pad,
                body_w,
            );
            for line in notice_body(bubble).lines() {
                let text = line.trim_end();
                if text.trim().is_empty() {
                    notice_row_linked(
                        ui,
                        &mut lines,
                        &mut links,
                        String::new(),
                        style,
                        body_pad,
                        body_w,
                    );
                } else {
                    notice_row_linked(
                        ui,
                        &mut lines,
                        &mut links,
                        text.to_string(),
                        style,
                        body_pad,
                        body_w,
                    );
                }
            }
        }
    } else {
        // 折叠：标题 + 待拍板 + 最近一次钟点 + 次数，收成一整行。
        let head_w = UnicodeWidthStr::width(mark) + UnicodeWidthStr::width(prefix.as_str());
        let used = head_w + UnicodeWidthStr::width(tail.as_str());
        let budget = wrap_w.saturating_sub(used).max(8);
        let mut items = notice_prefix_items(mark, &prefix, mark_style, style);
        items.push((
            Span::styled(notice_brief(&title, budget), title_style),
            title_link,
        ));
        if pending {
            items.push((Span::styled(" · 待拍板".to_string(), decision_style), None));
        }
        if !followup {
            items.push((
                Span::styled(format!(" · {}", hhmmss(newest)), style),
                None,
            ));
            if count > 1 {
                items.push((
                    Span::styled(format!(" · 已更新 {count} 次"), style),
                    None,
                ));
            }
        }
        notice_row_items_linked(ui, &mut lines, &mut links, items, indent, wrap_w);
    }
    Block {
        lines,
        ask: Vec::new(),
        replies: Vec::new(),
        names: Vec::new(),
        // 追问行不登记命中区：点不了，也不响应展开（定案）。
        notices: if followup {
            Vec::new()
        } else {
            vec![NoticeMark {
                line: 0,
                col: 0,
                w: cols.min(u16::MAX as usize) as u16,
                key: notice_key(index, group[0]),
            }]
        },
        links,
    }
}

fn render_record(ui: &UiState, b: &Bubble, cols: usize, pending: bool) -> Block {
    let mut lines = Vec::new();
    let style = Style::default().fg(ui.palette.dim);
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = cols.saturating_sub(indent).max(1);
    let text = format!("{}  {}", b.text.trim(), hhmmss(b.ts));
    let stop = stop_record(&b.text);
    for (index, row) in wrap_spans(vec![Span::styled(text, style)], wrap_w)
        .into_iter()
        .enumerate()
    {
        let mut spans = Vec::new();
        if index == 0 && stop {
            let name_at = indent.saturating_sub(1);
            if name_at > 0 {
                spans.push(Span::raw(" ".repeat(name_at)));
            }
            spans.push(Span::styled(
                "X ",
                Style::default()
                    .fg(ui.palette.err)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if index == 0 && b.phase == Phase::Accepted {
            spans.push(Span::styled("✓ ", Style::default().fg(ui.palette.online)));
        } else if index == 0 && pending {
            spans.push(Span::styled("? ", Style::default().fg(ui.palette.gold)));
        } else if indent > 0 {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        spans.extend(row);
        push_side(&mut lines, spans, cols, false);
    }
    Block {
        lines,
        ask: Vec::new(),
        replies: Vec::new(),
        names: Vec::new(),
        notices: Vec::new(),
        links: Vec::new(),
    }
}

pub(super) fn stop_record(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("job ") && text.ends_with(" 已停止")
}

/// 系统消息和后来的历史插在整段执行前面，保留会话顺序。
pub(super) fn insert_at_before_live(
    bubbles: &[Bubble],
    scope: rumi_core::protocol::Scope,
) -> Option<usize> {
    let live = bubbles
        .iter()
        .position(|b| b.scope == scope && matches!(b.phase, Phase::Thinking | Phase::Streaming))?;
    let mut at = live;
    while at > 0 && same_turn(&bubbles[at - 1], &bubbles[live]) {
        at -= 1;
    }
    Some(at)
}

/// 宽屏下对方回复的最大舒适阅读列宽（约 90–100 列），窄屏或分栏时自适应。
const MAX_PEER_READ_COLS: usize = 96;
/// 宽屏下用户气泡的最大列宽，右侧收紧与 rumi 回复拉开层次。
const MAX_SELF_READ_COLS: usize = 72;

fn bubble_cap(cols: usize) -> usize {
    let max = cols.max(1);
    (cols * 2 / 3).min(MAX_SELF_READ_COLS).clamp(1, max)
}

pub(super) fn peer_cap(cols: usize) -> usize {
    (cols.saturating_mul(8) / 10)
        .min(MAX_PEER_READ_COLS)
        .clamp(1, cols.max(1))
}

fn render_bubble(
    ui: &UiState,
    index: &TaskIndex,
    group: &[&Bubble],
    cols: usize,
    mine: bool,
    linked: (bool, bool),
    check: &mut RefCheck<'_>,
) -> Block {
    let cap = if mine {
        bubble_cap(cols)
    } else {
        peer_cap(cols)
    };
    let mut lines = Vec::new();
    let mut marks = Vec::new();
    let mut names = Vec::new();
    let mut links = Vec::new();
    let Some(head) = group.first().copied() else {
        return Block {
            lines,
            ask: marks,
            replies: Vec::new(),
            names,
            notices: Vec::new(),
            links: Vec::new(),
        };
    };
    let color = speaker_color(&ui.palette);
    let own = same_agent(&head.from, &ui.name) || user_side(ui, head);
    let name = if rumi_core::protocol::is_rumi(&head.from) {
        RUMI.to_string()
    } else if head.kind == Kind::Llm && own {
        "llm".into()
    } else if head.kind == Kind::Llm {
        format!("{}{AGENT_SEP}llm", head.from)
    } else if own {
        String::new()
    } else {
        head.from.clone()
    };
    let open = group.iter().any(|b| !speech_settled(b.phase));
    let spoken = group
        .iter()
        .rev()
        .find(|b| speech_settled(b.phase) && !b.text.trim().is_empty());
    let parked = open && spoken.is_some();
    let spoken_ts = spoken.map(|b| b.ts).unwrap_or(head.ts);
    let beat = if open { String::new() } else { hhmmss(head.ts) };
    let reserve = if beat.is_empty() { 0 } else { 8 };
    let shown = if name.is_empty() {
        String::new()
    } else {
        fit(&name, cap.saturating_sub(reserve).max(1))
    };
    let chips = name_chips(&name, &shown);
    let mut meta = Vec::new();
    if !shown.is_empty() {
        meta.push(Span::styled(
            shown,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    if head.tag == rumi_core::protocol::TAG_EXECUTOR_SESSION {
        let label = if meta.is_empty() {
            "私信"
        } else {
            " · 私信"
        };
        meta.push(Span::styled(label, Style::default().fg(ui.palette.dim)));
    }
    if !beat.is_empty() {
        let beat = if meta.is_empty() {
            beat
        } else {
            format!("  {beat}")
        };
        let beat_style = Style::default().fg(ui.palette.dim);
        meta.push(Span::styled(beat, beat_style));
    }
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = if mine {
        cap.saturating_sub(2).max(1)
    } else {
        let edge = cap.min(cols).max(indent + 3);
        // 正文对齐输入。尾行拐角比最长行再右一格，仍停在 8/10 内。
        edge.saturating_sub(indent + 2)
            .max(1)
            .min(cols.saturating_sub(indent + 1).max(1))
    };
    let mut parts = Vec::new();
    for b in group {
        // 没定稿不画正文。半截、Replace 都会被终稿盖掉，先露再盖就是闪。
        if !speech_settled(b.phase) {
            continue;
        }
        let body = if b.kind == Kind::Human {
            super::attachments::display(&b.text, 0).0
        } else if b.phase == Phase::Error && b.text != STOPPED && b.text.starts_with(STOPPED) {
            // hub 已经带上卡号与失败摘要，直接显示原文（裸「已停止」走下一支补出处）。
            b.text.clone()
        } else if b.phase == Phase::Error && b.text == STOPPED {
            if let Some(task) = index.task_of(b) {
                let title = crate::agent::llm::one_line(&task.title);
                format!("{STOPPED} · {title} [{}]", task.id)
            } else if let Some(job) = b.job_id.as_deref().filter(|job| !job.is_empty()) {
                format!("{STOPPED} [{job}]")
            } else {
                b.text.clone()
            }
        } else {
            b.text.clone()
        };
        let style = if b.phase == Phase::Error {
            Style::default().fg(ui.palette.err)
        } else {
            Style::default().fg(ui.palette.body)
        };
        let confirmation = (b.kind == Kind::Llm && b.phase == Phase::Done)
            .then(|| {
                b.tag
                    .strip_prefix(rumi_core::protocol::TAG_EXECUTOR_ACTION_CONFIRM)
            })
            .flatten()
            .filter(|code| !code.is_empty());
        let label = "确认执行（5 分钟内）";
        let part = if let Some((code, (preview, _))) = confirmation
            .zip(body.rsplit_once('\n'))
            .filter(|_| super::terminal::mouse_enabled() && wrap_w >= UnicodeWidthStr::width(label))
        {
            let mut rows = paint_body_with_check(ui, preview, style, wrap_w, check);
            rows.push(super::paint::LinkedRow {
                spans: vec![Span::styled(
                    label,
                    style.add_modifier(ratatui::style::Modifier::UNDERLINED),
                )],
                links: vec![Some(DictLink {
                    kind: LinkKind::ExecutorActionConfirm,
                    target: code.into(),
                })],
            });
            rows
        } else {
            paint_body_with_check(ui, &body, style, wrap_w, check)
        };
        // 折行后按这一条里最长的一行，不按最后一行。
        let width = part.iter().map(|r| span_width(&r.spans)).max().unwrap_or(0);
        let ask = ask_for(b);
        parts.push((part, width, ask));
    }
    let meta_w = span_width(&meta);
    const GAP: usize = 2;
    if mine {
        let max_body = parts.iter().map(|(_, w, _)| *w).max().unwrap_or(0);
        let header_block = GAP + meta_w.max(max_body);
        let mut head_spans = Vec::new();
        let lead = header_block.saturating_sub(meta_w);
        if lead > 0 {
            head_spans.push(Span::raw(" ".repeat(lead)));
        }
        head_spans.extend(meta);
        push_side(&mut lines, head_spans, cols, true);
        for (rows, width, ask) in parts {
            let block = GAP + width;
            // 右对齐：正文整块停在右缘，短行左侧补空格，链接列从整块左缘起算。
            let body_origin = cols.saturating_sub(block) + GAP;
            for row in rows {
                let cells = super::paint::link_cells(&row);
                let mut spans = vec![Span::raw(" ".repeat(GAP))];
                spans.extend(row.spans);
                pad_spans(&mut spans, block);
                push_side(&mut lines, spans, cols, true);
                remember_links(&mut links, &lines, body_origin, cells);
            }
            if let Some(text) = ask {
                let ask_w = UnicodeWidthStr::width(ASK).max(1);
                if ask_w <= block {
                    let mut tail = vec![Span::raw(" ".repeat(GAP)), ask_button(ui)];
                    pad_spans(&mut tail, block);
                    push_side(&mut lines, tail, cols, true);
                    let origin = cols.saturating_sub(block) + GAP;
                    remember(&mut marks, &lines, origin, ask_w, text);
                }
            }
        }
    } else {
        let mut head_line = Vec::new();
        let name_at = indent.saturating_sub(1);
        if name_at > 0 {
            head_line.push(Span::raw(" ".repeat(name_at)));
        }
        head_line.extend(meta);
        push_side(&mut lines, head_line, cols, false);
        remember_names(&mut names, &lines, name_at, &chips);
        let merged = parts.len() > 1 || linked.0 || linked.1;
        let last_i = parts.len().saturating_sub(1);
        let settled = group.last().is_some_and(|b| speech_settled(b.phase));
        for (i, (rows, _width, ask)) in parts.into_iter().enumerate() {
            let end = i == last_i;
            let n = rows.len();
            let mut rows = rows;
            let last_row = rows.pop();
            for (r, row) in rows.into_iter().enumerate() {
                let cells = super::paint::link_cells(&row);
                let mut spans = peer_lead(indent, link_glyph(merged, end && !linked.1, r), color);
                let origin = span_width(&spans);
                spans.extend(row.spans);
                push_side(&mut lines, spans, cols, false);
                remember_links(&mut links, &lines, origin, cells);
            }
            let r = n.saturating_sub(1);
            if end {
                if let Some(row) = last_row {
                    let cells = super::paint::link_cells(&row);
                    let mut spans = peer_lead(indent, link_glyph(merged, !linked.1, r), color);
                    let origin = span_width(&spans);
                    spans.extend(row.spans);
                    if parked {
                        spans.push(Span::raw("  ".to_string()));
                        spans.push(Span::styled(
                            hhmmss(spoken_ts),
                            Style::default().fg(ui.palette.dim),
                        ));
                    }
                    let ask_inline = if !parked && settled {
                        ask.as_ref().and_then(|text| {
                            let ask_w = UnicodeWidthStr::width(ASK).max(1);
                            let at = span_width(&spans) + 1;
                            (at + ask_w <= cols).then(|| (at, ask_w, text.clone()))
                        })
                    } else {
                        None
                    };
                    if let Some((at, ask_w, text)) = ask_inline {
                        spans.push(Span::raw(" "));
                        spans.push(ask_button(ui));
                        push_side(&mut lines, spans, cols, false);
                        remember(&mut marks, &lines, at, ask_w, text);
                        remember_links(&mut links, &lines, origin, cells);
                    } else {
                        push_side(&mut lines, spans, cols, false);
                        remember_links(&mut links, &lines, origin, cells);
                        if !parked && settled {
                            if let Some(text) = ask {
                                let ask_w = UnicodeWidthStr::width(ASK).max(1);
                                if indent + ask_w <= cols {
                                    let mut tail =
                                        peer_lead(indent, linked.1.then_some("│"), color);
                                    tail.push(ask_button(ui));
                                    push_side(&mut lines, tail, cols, false);
                                    remember(&mut marks, &lines, indent, ask_w, text);
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let Some(row) = last_row else {
                continue;
            };
            let cells = super::paint::link_cells(&row);
            let mut spans = peer_lead(indent, link_glyph(merged, false, r), color);
            let origin = span_width(&spans);
            spans.extend(row.spans);
            let Some(text) = ask else {
                push_side(&mut lines, spans, cols, false);
                remember_links(&mut links, &lines, origin, cells);
                continue;
            };
            let ask_w = UnicodeWidthStr::width(ASK);
            let at = span_width(&spans) + 1;
            if at + ask_w <= cols {
                spans.push(Span::raw(" "));
                spans.push(ask_button(ui));
                push_side(&mut lines, spans, cols, false);
                remember(&mut marks, &lines, at, ask_w, text);
                remember_links(&mut links, &lines, origin, cells.clone());
            } else {
                push_side(&mut lines, spans, cols, false);
                remember_links(&mut links, &lines, origin, cells);
                if indent + ask_w <= cols {
                    let mut tail = peer_lead(indent, Some("│"), color);
                    tail.push(ask_button(ui));
                    push_side(&mut lines, tail, cols, false);
                    remember(&mut marks, &lines, indent, ask_w, text);
                }
            }
        }
    }
    Block {
        lines,
        ask: marks,
        replies: Vec::new(),
        names,
        notices: Vec::new(),
        links,
    }
}

fn speech_settled(phase: Phase) -> bool {
    matches!(phase, Phase::Done | Phase::Error)
}

pub(super) fn link_glyph(merged: bool, end: bool, row: usize) -> Option<&'static str> {
    if !merged {
        None
    } else if !end {
        Some("│")
    } else if row == 0 {
        Some("└")
    } else {
        None
    }
}

pub(super) fn peer_lead(
    indent: usize,
    glyph: Option<&'static str>,
    color: Color,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Some(glyph) = glyph {
        spans.push(Span::styled(glyph, Style::default().fg(color)));
        let gap = indent.saturating_sub(UnicodeWidthStr::width(glyph));
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
    } else if indent > 0 {
        spans.push(Span::raw(" ".repeat(indent)));
    }
    spans
}

fn ask_button(ui: &UiState) -> Span<'static> {
    Span::styled(
        ASK,
        Style::default()
            .fg(ui.palette.err)
            .add_modifier(Modifier::BOLD),
    )
}

fn remember(marks: &mut Vec<AskMark>, lines: &[Line], col: usize, w: usize, text: String) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    marks.push(AskMark {
        line,
        col: col as u16,
        w: w as u16,
        text,
    });
}

/// 把一行正文里的可点词条记下来：`origin` 是正文起始列，列号按它右移。
fn remember_links(
    links: &mut Vec<LinkMark>,
    lines: &[Line<'_>],
    origin: usize,
    cells: Vec<(u16, u16, DictLink)>,
) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    for (col, w, link) in cells {
        links.push(LinkMark {
            line,
            col: origin.saturating_add(col as usize).min(u16::MAX as usize) as u16,
            w,
            link,
        });
    }
}

fn remember_names(marks: &mut Vec<NameMark>, lines: &[Line], origin: usize, chips: &[NameChip]) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    for chip in chips {
        if chip.w == 0 || chip.name.is_empty() {
            continue;
        }
        marks.push(NameMark {
            line,
            col: (origin + chip.at) as u16,
            w: chip.w as u16,
            name: chip.name.clone(),
        });
    }
}

/// 整段名字一个热区。`名字 · assistant` 拆成两个，点谁补谁。裁切掉的不单独成区。
fn name_chips(label: &str, shown: &str) -> Vec<NameChip> {
    if shown.is_empty() {
        return Vec::new();
    }
    let Some((person, agent)) = label.split_once(AGENT_SEP) else {
        return vec![NameChip {
            name: label.to_string(),
            at: 0,
            w: UnicodeWidthStr::width(shown),
        }];
    };
    let mut chips = Vec::new();
    let person_w = UnicodeWidthStr::width(person);
    if shown.starts_with(person) {
        if person_w > 0 {
            chips.push(NameChip {
                name: person.to_string(),
                at: 0,
                w: person_w,
            });
        }
        let rest = &shown[person.len()..];
        if let Some(agent_shown) = rest.strip_prefix(AGENT_SEP) {
            if agent_shown.starts_with(agent) {
                chips.push(NameChip {
                    name: agent.to_string(),
                    at: person_w + UnicodeWidthStr::width(AGENT_SEP),
                    w: UnicodeWidthStr::width(agent),
                });
            }
        }
    } else if person.starts_with(shown.trim_end_matches('…')) {
        chips.push(NameChip {
            name: person.to_string(),
            at: 0,
            w: UnicodeWidthStr::width(shown),
        });
    }
    chips
}

fn ask_for(b: &Bubble) -> Option<String> {
    if !technical_error(b.phase, &b.text) {
        return None;
    }
    Some(handoff_text(&b.from, &b.text))
}

fn technical_error(phase: Phase, text: &str) -> bool {
    if matches!(
        phase,
        Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
    ) {
        return false;
    }
    let t = text.trim();
    if t.is_empty() || t.starts_with(STOPPED) {
        return false;
    }
    if phase == Phase::Error {
        return true;
    }
    text.lines().any(error_line)
}

fn handoff_text(from: &str, text: &str) -> String {
    let excerpt = error_excerpt(text);
    if from.is_empty() {
        format!("这个报错帮我看一下：\n{excerpt}")
    } else {
        format!("这个报错帮我看一下（{from}）：\n{excerpt}")
    }
}

fn error_excerpt(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|l| error_line(l)).unwrap_or(0);
    let mut out = String::new();
    for line in lines.iter().skip(start).take(12) {
        let line = line.trim_end();
        if !out.is_empty() && out.len() + line.len() > 600 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        if out.len() >= 600 {
            break;
        }
    }
    if out.is_empty() {
        text.trim().chars().take(600).collect()
    } else {
        out
    }
}

fn error_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("error[")
        || t.contains("error[E")
        || lower.starts_with("fatal:")
        || lower.starts_with("panic:")
        || t.contains("panicked at")
        || (t.starts_with("thread '") && t.contains("panicked"))
        || lower.starts_with("traceback")
        || lower.starts_with("exception:")
        || lower.starts_with("exception in thread")
        || t.starts_with("npm ERR!")
        || lower.contains("syntaxerror:")
        || lower.contains("typeerror:")
        || lower.contains("referenceerror:")
}

fn speaker_color(palette: &Palette) -> Color {
    palette.mention
}

/// 对话正文：折行时把可点词条一起带走，供点击命中换算列宽。
/// 链接开关关着、正文里也没有命中时，渲染与只用 wrap_spans_hanging 逐字节一致。
#[cfg(test)]
fn paint_body(
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
) -> Vec<super::paint::LinkedRow<DictLink>> {
    paint_body_with_check(ui, text, base, width, &mut RefCheck::new(ui))
}

fn paint_body_with_check(
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
    check: &mut RefCheck<'_>,
) -> Vec<super::paint::LinkedRow<DictLink>> {
    let mut rows = Vec::new();
    let lines = super::markdown::paint_markdown_with_note_check(
        ui,
        text,
        base,
        width,
        ui.note_links,
        Some(&mut |name| check.missing_note(name)),
    );
    for mut line in lines {
        if line.spans.is_empty() {
            line.spans.push(Span::styled(String::new(), base));
            line.links.push(None);
        }
        let plain = super::markdown::line_plain(&line.spans);
        if plain.starts_with("↩ ") {
            for span in &mut line.spans {
                span.style = Style::default().fg(ui.palette.dim);
            }
        }
        let mut wrapped =
            super::paint::wrap_spans_links_hanging(line.spans, line.links, width, line.hang);
        downgrade_missing_task_refs(ui, &mut wrapped, check);
        rows.extend(wrapped);
    }
    if rows.is_empty() {
        rows.push(super::paint::LinkedRow {
            spans: vec![Span::styled(String::new(), base)],
            links: vec![None],
        });
    }
    rows
}

struct RefCheck<'a> {
    known_tasks: HashSet<String>,
    task_cache: HashMap<String, bool>,
    note_cache: HashMap<String, bool>,
    data: Option<&'a std::path::Path>,
    /// 远端 hub 时本机账本不作数；只有连本机 hub 或离线才回落本地账本。
    task_data: Option<&'a std::path::Path>,
    /// hub 侧笔记清单：远端 hub 时本地盘上没有这些篇，按盘判会把它们全标成查无此篇。
    hub: super::notes::Snapshot,
}

impl<'a> RefCheck<'a> {
    fn new(ui: &UiState) -> Self {
        let mut known_tasks = HashSet::new();
        for task in &ui.task_records {
            for id in std::iter::once(task.id.as_str())
                .chain(std::iter::once(task.job_id.as_str()))
                .chain(task.jobs.iter().map(String::as_str))
            {
                let id = id.trim();
                if !id.is_empty() {
                    known_tasks.insert(id.to_string());
                }
            }
        }
        let data = crate::data_dir();
        let local_hub = ui
            .hub_connected_index
            .and_then(|index| ui.hub_chain.get(index))
            .is_none_or(|candidate| crate::client::device::is_loopback_host(&candidate.host));
        Self {
            known_tasks,
            task_cache: HashMap::new(),
            note_cache: HashMap::new(),
            data,
            task_data: data.filter(|_| local_hub),
            hub: ui.hub_notes.snapshot(),
        }
    }

    fn hash_known_refs(&self, hasher: &mut DefaultHasher) {
        let mut sorted: Vec<_> = self.known_tasks.iter().collect();
        sorted.sort_unstable();
        sorted.hash(hasher);
        // hub 清单到货或模式切换：缺失判定变了，旧缓存要失效。
        self.hub.fingerprint().hash(hasher);
    }

    fn task_exists(&mut self, id: &str) -> bool {
        if self.known_tasks.contains(id) {
            return true;
        }
        if let Some(hit) = self.task_cache.get(id) {
            return *hit;
        }
        let hit = self
            .task_data
            .is_some_and(|data| crate::task_ops::resolve_task_id(data, id).is_some());
        self.task_cache.insert(id.to_string(), hit);
        hit
    }

    fn missing_note(&mut self, name: &str) -> bool {
        if let Some(&missing) = self.note_cache.get(name) {
            return missing;
        }
        // hub 清单说了算（远端 hub 时本地盘不作数）；没有清单才回落本地盘。
        if let Some(missing) = self.hub.missing(name) {
            self.note_cache.insert(name.to_owned(), missing);
            return missing;
        }
        let Some(data) = self.data else {
            return false;
        };
        let path = data.join("notes").join(format!("{name}.md"));
        let missing = match path.metadata() {
            Ok(metadata) => !metadata.is_file(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                crate::log_err_here(&format!("核验笔记 {name} 失败：{error}"));
                return false;
            }
        };
        self.note_cache.insert(name.to_owned(), missing);
        missing
    }
}

/// 已归档或不在当前活跃账本里的旧卡号：不再拼刺眼红字「（查无此卡）」，
/// 降噪为不可点的弱灰文字；仍在账本里的活跃卡继续保持可点击链接。
fn downgrade_missing_task_refs(
    ui: &UiState,
    rows: &mut [super::paint::LinkedRow<DictLink>],
    check: &mut RefCheck<'_>,
) {
    for row in rows.iter_mut() {
        for (span, link) in row.spans.iter_mut().zip(row.links.iter_mut()) {
            let missing = link.as_ref().is_some_and(|dict_link| {
                dict_link.kind == LinkKind::Task && !check.task_exists(dict_link.target.trim())
            });
            if missing {
                *link = None;
                span.style = Style::default().fg(ui.palette.dim);
            }
        }
    }
}

pub(super) fn working_line(_ui: &UiState, status: &str) -> String {
    let current = status
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with("接下来：")
                && !super::net_apply::is_step_result_line(line)
        })
        .unwrap_or("")
        .trim()
        .trim_start_matches("当前：");
    readable_line(quiet_progress(current))
}

/// 加载行整行显示宽度上限：约 24 个汉字（汉字算 2，英文算 1）。
const READABLE_WIDTH: usize = 48;

/// 长句收到一眼能读完的长度：超出上限就截断并补「…」。
/// 尽量截在空格或标点处；落在英文单词中间时退到这个单词之前，不把单词拦腰切断。
/// 只按宽度和空格、标点截，不按词表判断内容。
fn readable_line(line: String) -> String {
    let line = line.trim_end().to_string();
    if line.is_empty() || line == "正在" {
        return "正在思考中".into();
    }
    if UnicodeWidthStr::width(line.as_str()) <= READABLE_WIDTH {
        return line;
    }
    let budget = READABLE_WIDTH - 1;
    let mut used = 0;
    let mut hard = 0;
    for (i, c) in line.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        hard = i + c.len_utf8();
    }
    let is_break = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | '，' | '、' | ';' | '；' | ':' | '：' | '.' | '。' | '!' | '！' | '?' | '？'
                    | '(' | '（' | ')' | '）' | '「' | '」' | '“' | '”' | '/' | '—'
            )
    };
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
    let mut cut = hard;
    // 截断点落在英文单词中间：退到这个单词之前。
    if let (Some(prev), Some(next)) = (line[..hard].chars().last(), line[hard..].chars().next()) {
        if word(prev) && word(next) {
            let start = line[..hard]
                .char_indices()
                .rev()
                .find(|(_, c)| !word(*c))
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(0);
            if start > 0 {
                cut = start;
            }
        }
    }
    // 在截断点之前找最近的空格或标点。
    if let Some((i, c)) = line[..cut].char_indices().rev().find(|(_, c)| is_break(*c)) {
        let end = if c.is_whitespace() { i } else { i + c.len_utf8() };
        if end > "正在".len() {
            cut = end;
        }
    }
    let head = line[..cut].trim_end();
    if head.is_empty() || head == "正在" {
        let hard = line[..hard].trim_end();
        if hard.is_empty() || hard == "正在" {
            "正在思考中".into()
        } else {
            format!("{hard}…")
        }
    } else {
        format!("{head}…")
    }
}

/// 加载行去掉转圈；agent 侧思考阶段只推静态「正在思考中」，这里只做展示清理。
/// 旧 Hub 若仍推「正在思考：原文」，收成「正在思考中」。只去掉轮次和工具英文名。
fn quiet_progress(current: &str) -> String {
    let text = current.trim();
    if text.is_empty() {
        return "正在思考中".into();
    }
    if text.starts_with("正在思考：") {
        return "正在思考中".into();
    }
    // 「第 N 轮推理 → 读取文件、检索代码」只取已有的动作名。
    let text = if let Some(rest) = text.strip_prefix("第 ") {
        match rest.split_once(' ') {
            Some((n, tail))
                if !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_digit())
                    && (tail.starts_with("轮推理") || tail.starts_with("轮思路")) =>
            {
                let action = tail
                    .split_once('→')
                    .map(|(_, a)| a.trim())
                    .unwrap_or("")
                    .split('、')
                    .next()
                    .unwrap_or("")
                    .split(" 等 ")
                    .next()
                    .unwrap_or("")
                    .trim();
                if action.is_empty() {
                    return "正在思考中".into();
                }
                action
            }
            _ => text,
        }
    } else {
        text
    };
    // 「正在读取文件（read）」去掉括号里的工具英文名。
    let text = match text.split_once('（') {
        Some((head, tail)) if tail.trim_end_matches('）').chars().all(|c| c.is_ascii()) => head.trim(),
        _ => text,
    };
    with_zhengzai(text)
}

/// 前面加「正在」；英文开头的原文前留一个空格，形成中英混搭。
fn with_zhengzai(phrase: &str) -> String {
    if phrase.is_empty() {
        "正在思考中".into()
    } else if phrase.starts_with("正在") {
        phrase.to_string()
    } else if phrase.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        format!("正在 {phrase}")
    } else {
        format!("正在{phrase}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::{Scope, ServerMsg, Task};

    const CARD: &str = "1a24test-9f";
    const TITLE: &str = "自助餐 全量待完成跟进（按 MVP 评审稿）";
    const TEXT: &str = "⏰ 定时任务「自助餐 全量待完成跟进（按 MVP 评审稿）」开始运行";
    const TS: u64 = 1_796_562_208_000;

    #[test]
    fn executor_private_replies_are_rendered_on_replay_without_showing_other_dms() {
        use super::super::net_apply::apply_hist;
        use rumi_core::protocol::{Hist, TAG_EXECUTOR_SESSION};

        let mut ui = ui();
        for (id, tag, body) in [
            (
                "executor-line",
                TAG_EXECUTOR_SESSION,
                "!rumi executor config example",
            ),
            ("ordinary-dm", "", "unexpected private message"),
        ] {
            apply_hist(
                &mut ui,
                Hist::Msg {
                    id: id.into(),
                    scope: Scope::Dm,
                    from: "mac".into(),
                    to: Some(RUMI.into()),
                    text: body.into(),
                    ts: TS,
                    tag: tag.into(),
                    task_id: String::new(),
                },
            );
        }
        for (job_id, phase, text) in [
            ("configured", Phase::Done, "example configuration returned"),
            ("probe", Phase::Error, "example probe unavailable"),
        ] {
            apply_hist(
                &mut ui,
                Hist::Prog {
                    job_id: job_id.into(),
                    scope: Scope::Dm,
                    asker: "mac".into(),
                    runner: RUMI.into(),
                    to: Some(RUMI.into()),
                    phase,
                    text: text.into(),
                    ts: TS + 1,
                    gateway_diag: None,
                    turn: None,
                    tool_actions: Vec::new(),
                    card_status: None,
                    tag: TAG_EXECUTOR_SESSION.into(),
                    task_id: String::new(),
                },
            );
        }
        let transcript = layout(&ui, 100);
        let rendered = transcript
            .blocks
            .iter()
            .flat_map(|block| rows(&block.body))
            .collect::<Vec<_>>()
            .join("\n");
        for text in [
            "私信",
            "!rumi executor config example",
            "example configuration returned",
            "example probe unavailable",
        ] {
            assert!(rendered.contains(text), "{text}: {rendered}");
        }
        assert!(!rendered.contains("unexpected private message"));
    }

    fn card() -> Task {
        serde_json::from_value(serde_json::json!({
            "id": CARD,
            "job_id": "job-cron-1",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "mac",
            "title": TITLE,
            "status": "running",
            "result": "",
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("卡")
    }

    /// 用户自己的名字是 mac，hub 侧 Sys 到客户端后 `from` 固定记 `RUMI`：两者不同，
    /// 所以带标记的 Sys 能走到折叠分支，不会被 `same_agent` 当成自己说的话。
    fn ui() -> UiState {
        let mut ui = super::super::state::bare("mac");
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Tasks {
                tasks: vec![card()],
                pool: None,
            },
        );
        ui
    }

    /// 走真实收发路径：hub 的 Sys 帧 → 客户端气泡。cron 提示的 tag/task_id 就这两个口子。
    fn sys(ui: &mut UiState, tag: &str, task_id: &str) {
        super::super::net_apply::apply_server(
            ui,
            ServerMsg::Sys {
                text: TEXT.to_string(),
                ts: TS,
                tag: tag.to_string(),
                task_id: task_id.to_string(),
            },
        );
    }

    fn rows(block: &Block) -> Vec<String> {
        block
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn hub_command_renders_status_and_usage_in_the_transcript() {
        let mut ui = ui();
        super::super::commands::handle_cmd(&mut ui, "/hub", None, &mut None);
        let transcript = layout(&ui, 100);
        let lines = transcript.blocks.iter().flat_map(|block| &block.body.lines);
        let headings = lines
            .clone()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>();
        assert!(headings.contains(&"Hub 状态"));
        assert!(headings.contains(&"Hub 用法"));
        let rendered = lines
            .map(|line| super::super::markdown::line_plain(&line.spans))
            .collect::<Vec<_>>();
        for expected in [
            "候选链：0 跳",
            "尚无 Tailscale 快照",
            "端口通不等于鉴权通过",
        ] {
            assert!(
                rendered.iter().any(|row| row.contains(expected)),
                "{rendered:?}"
            );
        }
        let usage = rendered
            .iter()
            .position(|row| row.contains("Hub 用法"))
            .unwrap();
        let switches = rendered[usage + 1..]
            .iter()
            .filter(|row| row.contains("• ") && row.contains("/hub"))
            .collect::<Vec<_>>();
        assert_eq!(switches.len(), 2, "{rendered:?}");
        assert!(switches[0].contains("查看当前 Hub"));
        assert!(switches[1].contains("/hub <host[:port]>"));
        assert!(rendered.iter().all(|row| !row.contains('`')));
    }

    #[test]
    fn turn_details_stay_folded_and_separate_in_live_and_replayed_turns() {
        use rumi_core::protocol::{Hist, TurnDetails, TurnStats};

        let mut ui = ui();
        let stats = TurnStats {
            elapsed_ms: 1000,
            tool_calls: 1,
        };
        let replay = Hist::Prog {
            job_id: "previous".into(),
            scope: Scope::Room,
            asker: "mac".into(),
            runner: RUMI.into(),
            to: None,
            phase: Phase::Done,
            text: format!("笔记已写入。\n{}", stats.suffix()),
            ts: TS,
            gateway_diag: None,
            turn: Some(stats),
            tool_actions: vec!["管理笔记 write → 完成（2ms）".into()],
            card_status: None,
            tag: String::new(),
            task_id: String::new(),
        };
        super::super::net_apply::apply_hist(&mut ui, replay.clone());
        assert!(super::super::net_apply::seen_hist(&ui, &replay));
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: "current".into(),
                scope: Scope::Room,
                asker: "mac".into(),
                runner: RUMI.into(),
                to: None,
                phase: Phase::Error,
                text: format!("{STOPPED}：回读失败，未核实。"),
                ts: TS + 1,
                gateway_diag: None,
                details: TurnDetails::new(None, vec!["管理笔记 get → 失败（5ms）".into()]),
                tag: String::new(),
                task_id: String::new(),
            },
        );
        assert_eq!(ui.bubbles[0].text, "笔记已写入。");
        assert_eq!(ui.bubbles[1].text, format!("{STOPPED}：回读失败，未核实。"));
        let rendered = |view: &Transcript| {
            view.blocks
                .iter()
                .flat_map(|block| rows(&block.body))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // 默认关闭工具详情：正文正常显示，不出现「工具详情」折叠行。
        let hidden = layout(&ui, 100);
        let hidden_body = rendered(&hidden);
        assert!(hidden_body.contains("笔记已写入。") && hidden_body.contains("回读失败，未核实。"));
        assert!(!hidden_body.contains("工具详情"));
        assert!(hidden.window(0, hidden.total).notices.is_empty());

        // 开启 /tools 后按需展开查看工具详情。
        ui.show_tool_details = true;
        let folded = layout(&ui, 100);
        let body = rendered(&folded);
        assert!(body.contains("笔记已写入。") && body.contains("回读失败，未核实。"));
        assert!(!body.contains("2ms") && !body.contains("5ms") && !body.contains("⏱"));
        let marks = folded.window(0, folded.total).notices;
        assert_eq!(marks.len(), 2);
        ui.notice_open.insert(marks[0].key);
        let expanded = rendered(&layout(&ui, 100));
        assert!(expanded.contains("管理笔记 write → 完成（2ms）"));
        assert!(expanded.contains(&stats.suffix()));
        assert!(!expanded.contains("5ms"));
        ui.notice_open.insert(marks[1].key);
        assert!(rendered(&layout(&ui, 100)).contains("管理笔记 get → 失败（5ms）"));
    }

    /// 定时任务提示带上派发标记与卡号：折成和派发同一形态的一行，带卡名与卡号。
    #[test]
    fn cron_notice_with_tag_folds_into_a_dispatch_line() {
        let mut ui = ui();
        sys(&mut ui, rumi_core::protocol::TAG_DISPATCH, CARD);
        let b = ui.bubbles.last().expect("气泡");
        assert_eq!(b.from, RUMI, "Sys 到客户端后 from 固定是 rumi");
        let index = TaskIndex::new(&ui);
        assert!(is_notice(&ui, &index, b), "带派发标记的定时任务提示应折叠");
        assert_eq!(notice_tag(b), rumi_core::protocol::TAG_DISPATCH);
        assert_eq!(notice_card(&index, b), CARD, "折叠行要带得出卡号");
        let out = rows(&render_notice(&ui, &index, &[b], 120, false));
        assert!(out.len() == 1, "折叠后只占一行：{out:?}");
        assert!(
            out[0].trim_start().starts_with("← "),
            "行首是派发箭头：{out:?}"
        );
        assert!(out[0].contains(TITLE), "带上卡名：{out:?}");
        assert!(!out[0].contains(CARD), "不出现裸卡号：{out:?}");
        // 展开后原「⏰ 定时任务…」正文逐字可见，类别与卡信息并进首行。
        let open = rows(&render_notice(&ui, &index, &[b], 120, true));
        assert!(open[0].contains(TITLE), "{open:?}");
        assert!(open[0].contains("· 派发"), "类别收在首行：{open:?}");
        assert!(!open[0].contains(CARD), "首行不出现裸卡号：{open:?}");
        assert!(
            open.iter().any(|row| row.contains(TEXT)),
            "正文要能展开：{open:?}"
        );
    }

    #[test]
    fn cron_name_in_notice_is_linked_to_cron_detail() {
        let mut ui = ui();
        ui.cron_items.push(rumi_core::protocol::CronItem {
            id: "cron-1".into(),
            name: TITLE.into(),
            ..Default::default()
        });
        sys(&mut ui, rumi_core::protocol::TAG_DISPATCH, CARD);
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        let folded = render_notice(&ui, &index, &[b], 120, false);
        assert!(
            folded.links.iter().any(|mark| {
                mark.link.kind == LinkKind::Cron && mark.link.target == TITLE
            }),
            "折叠行也要挂 cron 链接"
        );
        let open = render_notice(&ui, &index, &[b], 120, true);
        assert!(
            open.links.iter().any(|mark| {
                mark.link.kind == LinkKind::Cron && mark.link.target == TITLE
            }),
            "展开行也要挂 cron 链接"
        );
    }

    /// 不带标记的旧记录（`note_live` 从前的形态）与今天一模一样：普通系统气泡，不折。
    #[test]
    fn cron_notice_without_tag_stays_a_plain_bubble() {
        let mut ui = ui();
        sys(&mut ui, "", "");
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        assert!(!is_notice(&ui, &index, b), "无标记的旧记录不动");
        assert_eq!(notice_card(&index, b), "", "旧记录挂不上卡号");
    }

    /// 追问回执：折成一行 `<< 追问 <卡名> · 卡 <卡号>`，不登记命中区、不接展开。
    #[test]
    fn followup_receipt_folds_into_one_line_without_hit_area() {
        let mut ui = ui();
        let receipt = format!("任务 {CARD} 正在执行：追问会在它下一次模型调用前插入这一轮");
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Sys {
                text: receipt,
                ts: TS,
                tag: String::new(),
                task_id: String::new(),
            },
        );
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        assert_eq!(
            notice_tag(b),
            rumi_core::protocol::TAG_FOLLOWUP,
            "回执正文要认成追问"
        );
        assert_eq!(notice_card(&index, b), CARD, "卡号从正文里取得出来");
        assert!(is_notice(&ui, &index, b), "追问回执要折");
        assert!(followup_notice(b), "这类行不接展开控件");
        let block = render_notice(&ui, &index, &[b], 120, false);
        let out = rows(&block);
        assert_eq!(out.len(), 1, "折叠后只占一行：{out:?}");
        assert!(
            out[0].trim_start().starts_with(&format!("<< 追问 {TITLE}")),
            "形态是 `<< 追问 <卡名>`：{out:?}"
        );
        assert!(!out[0].contains(CARD), "不出现裸卡号：{out:?}");
        assert!(
            !out[0].contains("正在执行"),
            "折叠行只留通知，不留回执全文：{out:?}"
        );
        assert!(block.notices.is_empty(), "追问行不登记点击命中区");
    }

    /// 用户手打的话里恰好带着回执字样、后面还接自己的话：不认成追问，仍走气泡。
    #[test]
    fn own_message_that_merely_starts_like_a_receipt_stays_a_bubble() {
        let mut ui = ui();
        let text = format!("任务 {CARD} 已带上这条追问继续（状态 running）；未新建卡 我还想说两句");
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "m-2".to_string(),
                scope: Scope::Room,
                from: "mac".to_string(),
                to: None,
                text,
                ts: TS,
                tag: String::new(),
                task_id: String::new(),
            },
        );
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        assert!(!is_notice(&ui, &index, b), "后面接了自己的话就不折");
        assert!(!followup_notice(b));
    }

    /// 自己发起的派单真建了卡：建卡后同一条 id 再投一次只补 tag/task_id，
    /// 这一行要从气泡改成通知行，并与同卡的结果回灌落进同一个容器。
    #[test]
    fn own_dispatch_with_card_folds_and_shares_the_card_group() {
        let mut ui = ui();
        let text = "把这轮评审稿的跟进项全部落卡";
        let msg = |tag: &str, task_id: &str| ServerMsg::Msg {
            id: "m-9".to_string(),
            scope: Scope::Room,
            from: "mac".to_string(),
            to: None,
            text: text.to_string(),
            ts: TS,
            tag: tag.to_string(),
            task_id: task_id.to_string(),
        };
        // 派发前：自己说的话，普通气泡。
        super::super::net_apply::apply_server(&mut ui, msg("", ""));
        let index = TaskIndex::new(&ui);
        assert!(
            !is_notice(&ui, &index, ui.bubbles.last().expect("气泡")),
            "派发前还是气泡"
        );
        // 建卡后补标：同一颗气泡，不另起一行。
        super::super::net_apply::apply_server(&mut ui, msg(rumi_core::protocol::TAG_ASSIGN, CARD));
        let mine: Vec<&Bubble> = ui
            .bubbles
            .iter()
            .filter(|b| b.job_id.as_deref() == Some("m-9"))
            .collect();
        assert_eq!(mine.len(), 1, "补标只改那颗气泡");
        let b = mine[0];
        assert_eq!(b.from, "mac", "发起人就是自己");
        let index = TaskIndex::new(&ui);
        assert!(is_notice(&ui, &index, b), "真建了卡的派发要折成通知行");
        assert_eq!(notice_card(&index, b), CARD, "折叠行要带得出卡号");
        let out = rows(&render_notice(&ui, &index, &[b], 120, false));
        assert_eq!(out.len(), 1, "折叠后只占一行：{out:?}");
        assert!(
            out[0].trim_start().starts_with("↳ "),
            "自己派发的方向是 `↳`：{out:?}"
        );
        assert!(out[0].contains(TITLE), "带上卡名：{out:?}");
        assert!(!out[0].contains(CARD), "不出现裸卡号：{out:?}");
        // 结果回灌：同一张卡，键相同，落进同一个容器。
        let result = Bubble {
            job_id: Some("job-cron-1".to_string()),
            scope: Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: RUMI.into(),
            text: "跑完了".to_string(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts: TS + 1,
            tag: rumi_core::protocol::TAG_RESULT.to_string(),
            task_id: CARD.to_string(),
        };
        assert!(is_notice(&ui, &index, &result), "回灌结论也是通知");
        assert_eq!(
            notice_key(&index, b),
            notice_key(&index, &result),
            "派发与同卡回灌同键，收在同一个容器"
        );
    }

    /// 自己说的话带派发标记但没卡号（没真建卡）：仍走气泡，不因为标记就折。
    #[test]
    fn own_message_without_card_stays_a_bubble() {
        let mut ui = ui();
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "m-8".to_string(),
                scope: Scope::Room,
                from: "mac".to_string(),
                to: None,
                text: TEXT.to_string(),
                ts: TS,
                tag: rumi_core::protocol::TAG_ASSIGN.to_string(),
                task_id: String::new(),
            },
        );
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        assert!(!is_notice(&ui, &index, b), "无卡号的自己的话不折");
    }

    /// 自己说的话不折：这条不受上面的标记影响。
    #[test]
    fn session_progress_is_speech_but_legacy_heartbeats_remain_folded() {
        let mut ui = ui();
        for (index, tag) in [
            rumi_core::protocol::TAG_SESSION_PROGRESS,
            rumi_core::protocol::TAG_SESSION_UPDATE,
        ]
        .into_iter()
        .enumerate()
        {
            super::super::net_apply::apply_server(
                &mut ui,
                ServerMsg::Msg {
                    id: index.to_string(),
                    scope: Scope::Room,
                    from: "rumi".into(),
                    to: None,
                    text: "已定位任务书。".into(),
                    ts: TS,
                    tag: tag.into(),
                    task_id: String::new(),
                },
            );
            let bubble = ui.bubbles.last().unwrap();
            assert_eq!(is_notice(&ui, &TaskIndex::new(&ui), bubble), index == 1);
        }
    }

    #[test]
    fn own_message_is_not_a_notice() {
        let mut ui = ui();
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "m-1".to_string(),
                scope: Scope::Room,
                from: "mac".to_string(),
                to: None,
                text: TEXT.to_string(),
                ts: TS,
                tag: String::new(),
                task_id: String::new(),
            },
        );
        let b = ui.bubbles.last().expect("气泡");
        let index = TaskIndex::new(&ui);
        assert!(!is_notice(&ui, &index, b));
        // 定稿气泡表头的钟点带秒；`hhmm` 本体不动，cron 列表与详情页步骤时间仍是 HH:MM。
        let out = rows(&render_bubble(
            &ui,
            &index,
            &[b],
            120,
            true,
            (false, false),
            &mut RefCheck::new(&ui),
        ));
        let clock = rumi_core::protocol::hhmmss(TS);
        assert_eq!(clock.len(), 8, "形如 HH:MM:SS：{clock}");
        assert_eq!(
            rumi_core::protocol::hhmm(TS),
            clock[..5],
            "秒只是接在分后面，HH:MM 一个字不变"
        );
        assert!(out[0].contains(&clock), "表头钟点带秒：{out:?}");
    }

    #[test]
    fn executor_action_preview_click_sends_only_the_hub_confirmation_id() {
        if !super::super::terminal::mouse_enabled() {
            return;
        }
        let mut ui = ui();
        let code = "cb8fb404-b269-4240-ad14-b80d78fb9c9b";
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: "draft".into(),
                scope: Scope::Room,
                asker: "mac".into(),
                runner: "bridge".into(),
                to: None,
                phase: Phase::Done,
                text: format!("预览：测试\n确认后回复 `@bridge confirm-{code}`"),
                ts: TS,
                gateway_diag: None,
                details: None,
                tag: format!("{}{code}", rumi_core::protocol::TAG_EXECUTOR_ACTION_CONFIRM),
                task_id: String::new(),
            },
        );
        let rendered = render_bubble(
            &ui,
            &TaskIndex::new(&ui),
            &[ui.bubbles.last().unwrap()],
            120,
            false,
            (false, false),
            &mut RefCheck::new(&ui),
        );
        let text = rows(&rendered).join("\n");
        assert!(text.contains("预览：测试"));
        assert!(!text.contains(code));
        assert!(text.contains("确认执行"));
        let mark = rendered
            .links
            .iter()
            .find(|mark| mark.link.kind == LinkKind::ExecutorActionConfirm)
            .unwrap();
        ui.link_marks.push(super::super::state::LinkHit {
            x: mark.col,
            y: mark.line as u16,
            w: mark.w,
            link: mark.link.clone(),
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(super::super::input::click_link(
            &mut ui,
            Some(&tx),
            mark.col,
            mark.line as u16
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            rumi_core::protocol::ClientMsg::ExecutorActionConfirm { confirmation_id }
                if confirmation_id == code
        ));
    }

    fn body_text(rows: &[super::super::paint::LinkedRow<DictLink>]) -> String {
        rows.iter()
            .flat_map(|row| row.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    #[test]
    fn missing_task_id_is_dimmed_without_red_suffix() {
        let ui = super::super::state::bare("mac");
        let rows = paint_body(
            &ui,
            "已完成任务 1a25d522e35-2b61，请验收。",
            Style::default(),
            200,
        );
        let text = body_text(&rows);
        assert!(!text.contains("（查无此卡）"), "缺失任务不再拼红字提示：{text}");
        assert!(
            rows.iter().all(|row| row.links.iter().all(Option::is_none)),
            "不在账本里的旧卡号不可点击"
        );
    }

    #[test]
    fn dispatch_notices_are_silenced_by_default_while_results_surface() {
        let mut ui = ui();
        sys(&mut ui, rumi_core::protocol::TAG_DISPATCH, CARD);
        let quiet = layout(&ui, 120);
        let quiet_text = quiet
            .blocks
            .iter()
            .flat_map(|block| rows(&block.body))
            .collect::<Vec<_>>()
            .join("
");
        assert!(!quiet_text.contains(TITLE), "默认静默派单过程：{quiet_text}");

        // 任务交付结果回到主对话流。
        ui.bubbles.push(Bubble {
            job_id: Some("job-cron-1".into()),
            scope: Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: RUMI.into(),
            text: "已交付结果".into(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts: TS + 10,
            tag: rumi_core::protocol::TAG_RESULT.into(),
            task_id: CARD.into(),
        });
        let surfaced = layout(&ui, 120);
        let surfaced_text = surfaced
            .blocks
            .iter()
            .flat_map(|block| rows(&block.body))
            .collect::<Vec<_>>()
            .join("
");
        assert!(surfaced_text.contains(TITLE), "终态交付要冒泡：{surfaced_text}");
    }


    #[test]
    fn awaiting_decision_notice_is_gold_linked_and_never_bare_id() {
        let mut ui = ui();
        sys(&mut ui, rumi_core::protocol::TAG_DISPATCH, CARD);
        let dispatch = ui.bubbles.last().expect("气泡").clone();
        let before_index = TaskIndex::new(&ui);
        let before_key = notice_cache_key(&before_index, &[&dispatch], 120, false);
        ui.task_records[0].await_owner = true;
        let index = TaskIndex::new(&ui);
        let after_key = notice_cache_key(&index, &[&dispatch], 120, false);
        assert_ne!(before_key, after_key, "待拍板状态变化要使通知缓存失效");
        assert!(
            notice_is_terminal_or_anomaly(&index, &[&dispatch]),
            "待拍板通知默认要冒泡"
        );

        let folded = render_notice(&ui, &index, &[&dispatch], 120, false);
        let out = rows(&folded);
        assert_eq!(out.len(), 1, "折叠成一行：{out:?}");
        assert!(out[0].contains(TITLE), "{out:?}");
        assert!(out[0].contains("待拍板"), "{out:?}");
        assert!(!out[0].contains(CARD), "不出现裸卡号：{out:?}");
        let pending = folded
            .lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains("待拍板"))
            .expect("待拍板标");
        assert_eq!(pending.style.fg, Some(ui.palette.gold));
        assert!(pending.style.add_modifier.contains(Modifier::BOLD));
        assert!(
            folded.links.iter().any(|link| {
                link.link.kind == LinkKind::Task && link.link.target == CARD
            }),
            "标题要挂任务链接"
        );
    }

    #[test]
    fn normal_bubbles_omit_corner_glyphs_and_cap_wide_reading_width() {
        let ui = ui();
        let index = TaskIndex::new(&ui);
        let user_b = Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Human,
            from: "mac".into(),
            text: "这个推进频率改成 10 分钟".into(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts: TS,
            tag: String::new(),
            task_id: String::new(),
        };
        let rumi_b = Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: RUMI.into(),
            text: "已改为每 10 分钟执行一次。".into(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts: TS + 1,
            tag: String::new(),
            task_id: String::new(),
        };
        let mut check = RefCheck::new(&ui);
        let mine_out = rows(&render_bubble(&ui, &index, &[&user_b], 180, true, (false, false), &mut check)).join("
");
        let peer_out = rows(&render_bubble(&ui, &index, &[&rumi_b], 180, false, (false, false), &mut check)).join("
");
        for glyph in ["╰", "╯", "↩"] {
            assert!(!mine_out.contains(glyph), "用户消息不应有冗余角标 {glyph}：{mine_out}");
            assert!(!peer_out.contains(glyph), "rumi 回复不应有冗余角标 {glyph}：{peer_out}");
        }
        assert!(peer_cap(180) <= 100 && peer_cap(180) >= 90);
        assert!(bubble_cap(180) <= 80);
        assert_eq!(peer_cap(24), 24 * 8 / 10);
    }

    #[test]
    fn existing_task_id_has_no_missing_marker() {
        let ui = ui();
        let rows = paint_body(
            &ui,
            &format!("已完成任务 {CARD}，请验收。"),
            Style::default(),
            200,
        );
        let text = body_text(&rows);
        assert!(!text.contains("（查无此卡）"), "存在任务不该报查无：{text}");
        // 防止未来改动把 CARD 从默认任务集中移走，留一个显式断言。
        assert!(ui.task_records.iter().any(|task| task.id == CARD));
    }


    #[test]
    fn deleted_task_link_keeps_readable_label_without_bare_id() {
        let mut ui = ui();
        ui.task_records.retain(|task| task.id != CARD);
        let rows = paint_body(
            &ui,
            "已完成 [旧项目收尾](rumi-task:1a25d522e35-2b61)，请验收。",
            Style::default(),
            200,
        );
        let text = body_text(&rows);
        assert!(text.contains("旧项目收尾"), "链接文字仍要可读：{text}");
        assert!(!text.contains("1a25d522e35-2b61"), "不显示裸卡号：{text}");
        assert!(!text.contains("（查无此卡）"), "不报查无此卡：{text}");
        assert!(
            rows.iter().all(|row| row.links.iter().all(Option::is_none)),
            "已删卡的链接不可点击"
        );
        let label_style = rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .find(|span| span.content.contains("旧项目收尾"))
            .expect("标题文字")
            .style;
        assert_eq!(label_style.fg, Some(ui.palette.dim));
    }

    #[test]
    fn existing_task_link_keeps_title_label_and_click_target() {
        let ui = ui();
        let rows = paint_body(
            &ui,
            &format!("已完成 [{TITLE}](rumi-task:{CARD})，请验收。"),
            Style::default(),
            200,
        );
        let text = body_text(&rows);
        assert!(text.contains(TITLE), "显示标题：{text}");
        assert!(!text.contains(CARD), "不显示裸卡号：{text}");
        let link = rows
            .iter()
            .flat_map(|row| row.links.iter().flatten())
            .find(|link| link.kind == LinkKind::Task)
            .expect("任务链接");
        assert_eq!(link.target, CARD);
    }

    fn paint_note_fixture(
        ui: &UiState,
        tag: &str,
        text: &str,
        existing: bool,
        width: usize,
    ) -> Vec<super::super::paint::LinkedRow<DictLink>> {
        let dir =
            std::env::temp_dir().join(format!("rumi-tui-note-ref-{}-{tag}", std::process::id()));
        let notes = dir.join("notes");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&notes).unwrap();
        let note = notes.join("R-Rumi-任务卡.md");
        if existing {
            std::fs::write(&note, "# 任务卡").unwrap();
        }
        let mut check = RefCheck::new(ui);
        check.data = Some(&dir);
        let rows = paint_body_with_check(
            ui,
            text,
            Style::default().fg(ui.palette.body),
            width,
            &mut check,
        );
        if existing {
            std::fs::remove_file(note).unwrap();
        }
        std::fs::remove_dir(notes).unwrap();
        std::fs::remove_dir(dir).unwrap();
        rows
    }

    fn note_fixture_ui(level: crate::client::theme::ColorLevel) -> UiState {
        let mut ui = super::super::state::bare("mac");
        ui.palette = Palette::resolve(crate::client::theme::ThemeKind::Color, level);
        ui
    }

    #[test]
    fn missing_note_names_are_dimmed_without_suffix() {
        let mut ui = note_fixture_ui(crate::client::theme::ColorLevel::TrueColor);
        let text = "笔记 R-Rumi-任务卡-编排建卡，再见 R-Rumi-任务卡-编排建卡.md。";
        let rows = paint_note_fixture(&ui, "missing", text, false, 200);
        let rendered = body_text(&rows);
        assert_eq!(rendered, text);
        assert!(!rendered.contains("（查无此笔记）"));
        let dimmed: Vec<_> = rows[0]
            .spans
            .iter()
            .filter(|span| span.style.fg == Some(ui.palette.dim))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(
            dimmed,
            ["R-Rumi-任务卡-编排建卡", "R-Rumi-任务卡-编排建卡.md"]
        );
        ui.transcript_origin = (0, 0);
        ui.transcript_size = (200, 1);
        ui.selectable_lines = vec![rendered];
        assert_eq!(
            super::super::frame::selected_text(&ui, (0, 0), (199, 0)).as_deref(),
            Some(text)
        );
    }

    #[test]
    fn missing_note_name_stays_dimmed_across_inline_styles_and_wrap() {
        let ui = note_fixture_ui(crate::client::theme::ColorLevel::TrueColor);
        let rows = paint_note_fixture(&ui, "wrapped", "R-Rumi-**任务卡**.md", false, 6);
        assert!(rows.len() > 1);
        assert_eq!(body_text(&rows), "R-Rumi-任务卡.md");
        assert!(rows
            .iter()
            .flat_map(|row| &row.spans)
            .all(|span| span.style.fg == Some(ui.palette.dim)));
        assert!(rows.iter().flat_map(|row| &row.spans).any(|span| {
            span.content.contains('任') && span.style.add_modifier.contains(Modifier::BOLD)
        }));
    }

    #[test]
    fn missing_note_name_stays_dimmed_in_wrapped_table_header() {
        let ui = note_fixture_ui(crate::client::theme::ColorLevel::TrueColor);
        let rows = paint_note_fixture(
            &ui,
            "table",
            "| R-Rumi-任务卡 |\n| --- |\n| 内容 |",
            false,
            10,
        );
        let headers: Vec<_> = rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .collect();
        assert!(headers.len() > 1);
        assert!(headers
            .iter()
            .all(|span| span.style.fg == Some(ui.palette.dim)));
        assert_eq!(
            headers
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "R-Rumi-任务卡"
        );
    }

    #[test]
    fn existing_note_name_keeps_markdown_style_and_links() {
        let ui = note_fixture_ui(crate::client::theme::ColorLevel::TrueColor);
        let text = "笔记 [[R-Rumi-任务卡.md]]";
        let rows = paint_note_fixture(&ui, "existing", text, true, 11);
        let mut check = RefCheck::new(&ui);
        check.data = None;
        let baseline = paint_body_with_check(
            &ui,
            text,
            Style::default().fg(ui.palette.body),
            11,
            &mut check,
        );
        assert_eq!(rows.len(), baseline.len());
        assert!(rows.len() > 1);
        assert!(rows.iter().any(|row| row.links.iter().any(Option::is_some)));
        for (row, baseline) in rows.iter().zip(baseline) {
            assert_eq!(row.spans, baseline.spans);
            assert_eq!(row.links, baseline.links);
        }
    }

    #[test]
    fn missing_note_name_in_colorless_theme_has_no_suffix() {
        let ui = note_fixture_ui(crate::client::theme::ColorLevel::None);
        let text = "笔记 R-Rumi-任务卡.md";
        let rows = paint_note_fixture(&ui, "colorless", text, false, 200);
        assert_eq!(ui.palette.dim, Color::Reset);
        assert_eq!(body_text(&rows), text);
        assert!(!body_text(&rows).contains("（查无此笔记）"));
    }

    #[test]
    fn commit_hash_has_no_missing_marker() {
        let ui = super::super::state::bare("mac");
        let text = "提交 deadbeef1234567，再见 DEADBEEF1234567。";
        let rows = paint_body(&ui, &text, Style::default(), 200);
        assert_eq!(body_text(&rows), text);
    }
}
