//! 对话气泡：名字、时间、思考态、空态、正文里的 @。

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::client::theme::Palette;
use rumi_core::protocol::{hhmm, Phase, RUMI, STOPPED};

use super::paint::{fit, pad_spans, push_side, span_width, wrap_spans, wrap_spans_hanging, PROMPT};
use super::progress::TaskIndex;
use super::{visible, Bubble, Kind, UiState, View};

pub(super) const SPIN: [&str; 4] = ["◐", "◓", "◑", "◒"];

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
/// 名字（含 rumi）可点。点了往输入框补 @名字，光标留在后面。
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
struct Block {
    lines: Vec<Line<'static>>,
    ask: Vec<AskMark>,
    replies: Vec<ReplyMark>,
    names: Vec<NameMark>,
    notices: Vec<NoticeMark>,
}

/// 视口里的内容：行已经裁好，可点区域带全局行号。
pub(super) struct Window {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) marks: Vec<AskMark>,
    pub(super) replies: Vec<ReplyMark>,
    pub(super) names: Vec<NameMark>,
    /// 折叠通知的可点区域（行号是全局行号）。
    pub(super) notices: Vec<NoticeMark>,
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

    /// （命中，重建）段数，测速和测试用。
    pub(super) fn stats(&self) -> (u64, u64) {
        let inner = self.inner.borrow();
        (inner.hits, inner.misses)
    }

    pub(super) fn reset_stats(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.hits = 0;
        inner.misses = 0;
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
fn global_key(ui: &UiState) -> u64 {
    let mut hasher = DefaultHasher::new();
    format!("{:?}", ui.palette).hash(&mut hasher);
    ui.name.hash(&mut hasher);
    ui.peers.hash(&mut hasher);
    ui.dictionary.fingerprint().hash(&mut hasher);
    hasher.finish()
}

fn phase_tag(phase: Phase) -> &'static str {
    match phase {
        Phase::Thinking => "thinking",
        Phase::Streaming => "streaming",
        Phase::Replace => "replace",
        Phase::Note => "note",
        Phase::Pulse => "pulse",
        Phase::Done => "done",
        Phase::Error => "error",
        Phase::Accepted => "accepted",
        Phase::Blocked => "blocked",
        Phase::Handoff => "handoff",
        Phase::Continue => "continue",
        Phase::Other => "other",
    }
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
    pub task_id: String,
}

#[derive(Clone)]
pub(super) struct NameMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub name: String,
}

struct NameChip {
    name: String,
    at: usize,
    w: usize,
}

const ASK: &str = "⚠";
const REPLY: &str = "↩";

pub(super) fn layout(ui: &UiState, width: u16) -> Transcript {
    let cols = width as usize;
    let index = TaskIndex::new(ui);
    let latest = super::activity::latest_dialogue(ui);
    let shown: Vec<&Bubble> = ui
        .bubbles
        .iter()
        .filter(|b| {
            visible(b, ui)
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
    let mut builder = Builder::new(&ui.transcript_cache, global_key(ui));
    let mut i = 0;
    let mut prev_record = false;
    while i < shown.len() {
        if is_notice(ui, shown[i]) {
            if !builder.is_empty() && !prev_record {
                builder.blank();
            }
            let bubble = shown[i];
            let open = ui.notice_open.contains(&notice_key(bubble));
            builder.push(notice_cache_key(bubble, cols, open), || {
                render_notice(ui, bubble, cols, open)
            });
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
        let mine = shown[i].kind == Kind::Human && shown[i].from == ui.name;
        let cap = if mine {
            bubble_cap(cols)
        } else {
            peer_cap(cols)
        };
        let group = &shown[i..j];
        if !group
            .iter()
            .any(|bubble| speech_settled(bubble.phase) && !bubble.text.trim().is_empty())
        {
            i = j;
            continue;
        }
        if !builder.is_empty() {
            builder.blank();
        }
        let linked = (links[i].0, links[j - 1].1);
        builder.push(bubble_key(&index, group, cols, cap, mine, linked), || {
            render_bubble(ui, &index, group, cols, cap, mine, linked)
        });
        i = j;
    }
    // Sys/Hist::Sys 没有任务标识；待确认记录直接取任务快照，不从通知正文反推状态。
    for task in ui.tasks.records() {
        let Some(confirmation) = task.confirmation.as_ref().filter(|confirmation| {
            task.status == "blocked" && confirmation.answer.is_none() && !confirmation.withdrawn
        }) else {
            continue;
        };
        let bubble = Bubble {
            job_id: Some(task.job_id.clone()),
            scope: task.scope,
            peer: task.peer.clone(),
            kind: Kind::Sys,
            from: task.runner.clone(),
            text: confirmation.question.prompt.clone(),
            status: String::new(),
            phase: Phase::Blocked,
            ts: task.updated_ms,
            tag: String::new(),
            task_id: String::new(),
        };
        if visible(&bubble, ui) {
            if !builder.is_empty() && !prev_record {
                builder.blank();
            }
            builder.push(record_key(&bubble, cols, true), || {
                render_record(ui, &bubble, cols, true)
            });
            prev_record = true;
        }
    }
    if builder.is_empty() {
        let empty = match &ui.view {
            View::Room => "  还没有话。回车发送，@名字 问对方。",
            View::Dm(_) => "  还没有私信。",
        };
        let style = Style::default().fg(ui.palette.dim);
        builder.push(signature(|h| empty.hash(h)), move || Block {
            lines: vec![Line::from(Span::styled(empty, style))],
            ask: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
        });
    }
    builder.finish()
}

/// 一段系统记录的签名：正文、钟点、阶段、前缀标记、宽度。
fn record_key(b: &Bubble, cols: usize, pending: bool) -> u64 {
    signature(|h| {
        cols.hash(h);
        pending.hash(h);
        b.text.hash(h);
        b.ts.hash(h);
        phase_tag(b.phase).hash(h);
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
            phase_tag(b.phase).hash(h);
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
        || t.starts_with("断线任务")
        || t.starts_with("已重连")
        || t.contains("两段都在跑，这句先排队")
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

/// 标记过的通知：`bot` 间通知、任务派发与建卡回报，旧记录按前缀回退。
/// TUI 里默认收成一行，点一下展开原文、再点折回；展开后按 `t` 跳它的卡。
pub(super) fn is_notice(ui: &UiState, b: &Bubble) -> bool {
    // rumi 正式回答永远整段可见，带上标记也不折。
    if b.kind == Kind::Llm {
        return false;
    }
    // 自己说的话不折：那是这轮对话本身，不是别人发来的通知。
    if !ui.name.is_empty() && b.from == ui.name {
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

/// 通知的稳定键：钟点 + 来源 + 正文，重复渲染也能对上折叠状态。
pub(super) fn notice_key(b: &Bubble) -> u64 {
    signature(|h| {
        b.ts.hash(h);
        b.from.hash(h);
        b.text.hash(h);
    })
}

fn notice_cache_key(b: &Bubble, cols: usize, open: bool) -> u64 {
    signature(|h| {
        cols.hash(h);
        open.hash(h);
        b.tag.hash(h);
        b.task_id.hash(h);
        b.text.hash(h);
        b.ts.hash(h);
        b.from.hash(h);
    })
}

fn notice_tag(b: &Bubble) -> &str {
    if b.tag.is_empty() {
        rumi_core::protocol::legacy_tag(&b.text)
    } else {
        b.tag.as_str()
    }
}

fn notice_card(b: &Bubble) -> String {
    if b.task_id.is_empty() {
        rumi_core::protocol::legacy_task_id(&b.text)
    } else {
        b.task_id.clone()
    }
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

/// 卡号太长时只留后 8 位：折叠行要短，认卡靠尾段。
fn notice_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 10 {
        return id.to_string();
    }
    chars[chars.len() - 8..].iter().collect()
}

fn render_notice(ui: &UiState, b: &Bubble, cols: usize, open: bool) -> Block {
    let style = Style::default().fg(ui.palette.dim);
    let tag = notice_tag(b);
    let card = notice_card(b);
    let label = match tag {
        rumi_core::protocol::TAG_DISPATCH => "派发",
        rumi_core::protocol::TAG_ASSIGN => "指派",
        _ => "通知",
    };
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = cols.saturating_sub(indent).max(1);
    let mut head = if open { "▾ " } else { "▸ " }.to_string();
    head.push_str(&format!("[{label}] "));
    if open {
        if !card.is_empty() {
            head.push_str(&format!("卡 {} · ", notice_id(&card)));
        }
        head.push_str(&format!("{} · ", hhmm(b.ts)));
    } else {
        let mut tail = String::new();
        if !card.is_empty() {
            tail.push_str(&format!(" · 卡 {}", notice_id(&card)));
        }
        tail.push_str(&format!(" · {}", hhmm(b.ts)));
        // 摘要按剩余宽度截断：折叠行必须收成一整行。
        let used = UnicodeWidthStr::width(head.as_str()) + UnicodeWidthStr::width(tail.as_str());
        let budget = wrap_w.saturating_sub(used).max(8);
        head.push_str(&notice_brief(&b.text, budget));
        head.push_str(&tail);
    }
    let mut lines = Vec::new();
    for row in wrap_spans(vec![Span::styled(head, style)], wrap_w) {
        let mut spans = vec![Span::raw(" ".repeat(indent))];
        spans.extend(row);
        lines.push(Line::from(spans));
    }
    if open {
        for row in wrap_spans(vec![Span::styled(b.text.trim().to_string(), style)], wrap_w) {
            let mut spans = vec![Span::raw(" ".repeat(indent))];
            spans.extend(row);
            lines.push(Line::from(spans));
        }
    }
    Block {
        lines,
        ask: Vec::new(),
        replies: Vec::new(),
        names: Vec::new(),
        notices: vec![NoticeMark {
            line: 0,
            col: 0,
            w: cols.min(u16::MAX as usize) as u16,
            key: notice_key(b),
            task_id: card,
        }],
    }
}

fn render_record(ui: &UiState, b: &Bubble, cols: usize, pending: bool) -> Block {
    let mut lines = Vec::new();
    let style = Style::default().fg(ui.palette.dim);
    let indent = UnicodeWidthStr::width(PROMPT);
    let wrap_w = cols.saturating_sub(indent).max(1);
    let text = format!("{}  {}", b.text.trim(), hhmm(b.ts));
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
    }
}

fn stop_record(text: &str) -> bool {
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

fn bubble_cap(cols: usize) -> usize {
    let max = cols.max(1);
    (cols * 2 / 3).clamp(1, max)
}

fn peer_cap(cols: usize) -> usize {
    (cols.saturating_mul(8) / 10).clamp(1, cols.max(1))
}

fn render_bubble(
    ui: &UiState,
    index: &TaskIndex,
    group: &[&Bubble],
    cols: usize,
    cap: usize,
    mine: bool,
    linked: (bool, bool),
) -> Block {
    let mut lines = Vec::new();
    let mut marks = Vec::new();
    let mut replies = Vec::new();
    let mut names = Vec::new();
    let Some(head) = group.first().copied() else {
        return Block {
            lines,
            ask: marks,
            replies,
            names,
            notices: Vec::new(),
        };
    };
    let color = speaker_color(&ui.palette);
    let own = head.from == ui.name;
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
    let beat = if open { String::new() } else { hhmm(head.ts) };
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
            Style::default().fg(ui.palette.self_corner)
        };
        let part = paint_body(ui, &body, style, wrap_w);
        // 折行后按这一条里最长的一行，不按最后一行。
        let width = part.iter().map(|r| span_width(r)).max().unwrap_or(0);
        let ask = ask_for(b);
        parts.push((part, width, ask));
    }
    let quote = reply_quote(group);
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
        let last = parts.len().saturating_sub(1);
        for (i, (rows, width, ask)) in parts.into_iter().enumerate() {
            let block = GAP + width;
            for row in rows {
                let mut spans = vec![Span::raw(" ".repeat(GAP))];
                spans.extend(row);
                pad_spans(&mut spans, block);
                push_side(&mut lines, spans, cols, true);
            }
            let mut tail = vec![Span::styled(
                "╰",
                Style::default().fg(ui.palette.self_corner),
            )];
            let reply = if i == last { quote.clone() } else { None };
            let fitted = icons_that_fit(tail_icons(ui, reply, ask), block.saturating_sub(1));
            let mut off = 1usize;
            let mut placed = Vec::new();
            for icon in &fitted {
                let w = icon_width(icon);
                tail.push(Span::raw(" "));
                tail.push(icon_span(icon));
                off += 1;
                placed.push((off, icon.clone()));
                off += w;
            }
            pad_spans(&mut tail, block);
            push_side(&mut lines, tail, cols, true);
            let origin = cols.saturating_sub(block);
            for (glyph_off, icon) in placed {
                note_icon(&mut marks, &mut replies, &lines, origin + glyph_off, &icon);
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
        for (i, (rows, width, ask)) in parts.into_iter().enumerate() {
            let end = i == last_i;
            let n = rows.len();
            let mut rows = rows;
            let last_row = rows.pop();
            for (r, row) in rows.into_iter().enumerate() {
                let mut spans = peer_lead(indent, link_glyph(merged, end && !linked.1, r), color);
                spans.extend(row);
                push_side(&mut lines, spans, cols, false);
            }
            let r = n.saturating_sub(1);
            if end {
                if let Some(row) = last_row {
                    let mut spans = peer_lead(indent, link_glyph(merged, !linked.1, r), color);
                    spans.extend(row);
                    if parked {
                        spans.push(Span::raw("  ".to_string()));
                        spans.push(Span::styled(
                            hhmm(spoken_ts),
                            Style::default().fg(ui.palette.dim),
                        ));
                    }
                    push_side(&mut lines, spans, cols, false);
                }
                if parked || !settled {
                    continue;
                }
                let at = indent + width + 1;
                let mut tail = peer_lead(indent, linked.1.then_some("│"), color);
                pad_spans(&mut tail, at);
                tail.push(Span::styled("╯", Style::default().fg(color)));
                let icons = tail_icons(ui, quote.clone(), ask);
                let mut col = at + 2;
                let mut placed = Vec::new();
                for icon in &icons {
                    let w = icon_width(icon);
                    if col + w > cols {
                        break;
                    }
                    tail.push(Span::raw(" "));
                    tail.push(icon_span(icon));
                    placed.push((col, icon.clone()));
                    col += 1 + w;
                }
                push_side(&mut lines, tail, cols, false);
                for (col, icon) in placed {
                    note_icon(&mut marks, &mut replies, &lines, col, &icon);
                }
                continue;
            }
            let Some(row) = last_row else {
                continue;
            };
            let mut spans = peer_lead(indent, link_glyph(merged, false, r), color);
            spans.extend(row);
            let Some(text) = ask else {
                push_side(&mut lines, spans, cols, false);
                continue;
            };
            let ask_w = UnicodeWidthStr::width(ASK);
            let at = span_width(&spans) + 1;
            if at + ask_w <= cols {
                spans.push(Span::raw(" "));
                spans.push(ask_button(ui));
                push_side(&mut lines, spans, cols, false);
                remember(&mut marks, &lines, at, ask_w, text);
            } else {
                push_side(&mut lines, spans, cols, false);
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
        replies,
        names,
        notices: Vec::new(),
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
    icon_span(&TailIcon {
        glyph: ASK,
        style: Style::default()
            .fg(ui.palette.err)
            .add_modifier(Modifier::BOLD),
        ask: true,
        text: String::new(),
    })
}

#[derive(Clone)]
struct TailIcon {
    glyph: &'static str,
    style: Style,
    ask: bool,
    text: String,
}

fn tail_icons(ui: &UiState, reply: Option<String>, ask: Option<String>) -> Vec<TailIcon> {
    let mut icons = Vec::new();
    if let Some(text) = reply {
        icons.push(TailIcon {
            glyph: REPLY,
            style: Style::default().fg(ui.palette.reply),
            ask: false,
            text,
        });
    }
    if let Some(text) = ask {
        icons.push(TailIcon {
            glyph: ASK,
            style: Style::default()
                .fg(ui.palette.err)
                .add_modifier(Modifier::BOLD),
            ask: true,
            text,
        });
    }
    icons
}

fn icons_that_fit(icons: Vec<TailIcon>, room: usize) -> Vec<TailIcon> {
    let need: usize = icons.iter().map(|i| 1 + icon_width(i)).sum();
    if need <= room {
        return icons;
    }
    if let Some(ask) = icons.iter().find(|i| i.ask) {
        if 1 + icon_width(ask) <= room {
            return vec![ask.clone()];
        }
    }
    icons
        .into_iter()
        .find(|i| 1 + icon_width(i) <= room)
        .into_iter()
        .collect()
}

fn icon_span(icon: &TailIcon) -> Span<'static> {
    Span::styled(icon.glyph, icon.style)
}

fn icon_width(icon: &TailIcon) -> usize {
    UnicodeWidthStr::width(icon.glyph).max(1)
}

fn note_icon(
    marks: &mut Vec<AskMark>,
    replies: &mut Vec<ReplyMark>,
    lines: &[Line],
    col: usize,
    icon: &TailIcon,
) {
    let w = icon_width(icon);
    // 图标前那格空格也算热区，目标和原来的「问」一样宽。
    let (col, w) = if col > 0 { (col - 1, w + 1) } else { (col, w) };
    if icon.ask {
        remember(marks, lines, col, w, icon.text.clone());
    } else {
        remember_reply(replies, lines, col, w, icon.text.clone());
    }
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

fn remember_reply(marks: &mut Vec<ReplyMark>, lines: &[Line], col: usize, w: usize, text: String) {
    let Some(line) = lines.len().checked_sub(1) else {
        return;
    };
    marks.push(ReplyMark {
        line,
        col: col as u16,
        w: w as u16,
        text,
    });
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

/// 整段名字一个热区。`名字 · copilot` 拆成两个，点谁补谁。裁切掉的不单独成区。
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

fn reply_quote(group: &[&Bubble]) -> Option<String> {
    let mut bits = Vec::new();
    for b in group {
        if !speech_settled(b.phase) {
            continue;
        }
        let line = b.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() || line.starts_with(STOPPED) {
            continue;
        }
        bits.push(line);
    }
    if bits.is_empty() {
        return None;
    }
    let from = quote_name(group[0]);
    let mut out = String::new();
    for (i, bit) in bits.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str("> ");
        if i == 0 {
            out.push_str(REPLY);
            out.push(' ');
            if !from.is_empty() {
                out.push_str(&from);
                out.push('：');
            }
        }
        out.push_str(bit);
    }
    Some(out)
}

fn quote_name(b: &Bubble) -> String {
    if b.kind == Kind::Sys || rumi_core::protocol::is_rumi(&b.from) {
        return RUMI.to_string();
    }
    if b.kind == Kind::Llm {
        return if b.from.is_empty() {
            "llm".into()
        } else {
            format!("{}{AGENT_SEP}llm", b.from)
        };
    }
    b.from.clone()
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

fn paint_body(ui: &UiState, text: &str, base: Style, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows = Vec::new();
    for mut line in super::markdown::paint_markdown(ui, text, base, width) {
        if line.spans.is_empty() {
            line.spans.push(Span::styled(String::new(), base));
        }
        if super::markdown::line_plain(&line.spans).starts_with("↩ ") {
            for span in &mut line.spans {
                span.style = Style::default().fg(ui.palette.dim);
            }
        }
        rows.extend(wrap_spans_hanging(line.spans, width, line.hang));
    }
    if rows.is_empty() {
        rows.push(vec![Span::styled(String::new(), base)]);
    }
    rows
}

pub(super) fn working_line(ui: &UiState, status: &str) -> String {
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
    let current = if current.is_empty() {
        "正在思考中"
    } else {
        current
    };
    let spin = SPIN[ui.spin % SPIN.len()];
    format!("{spin} {current}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::Scope;

    #[test]
    fn reply_quote_is_a_markdown_block_apart_from_my_words() {
        let b = Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Human,
            from: "alice".into(),
            text: "第一句 @bob".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        };
        let quote = reply_quote(&[&b]).expect("quote");
        assert_eq!(quote, "> ↩ alice：第一句 @bob");
        let ui = crate::client::tui::tests::sample();
        let lines = paint_body(
            &ui,
            &format!("{quote}\n\n我的问题"),
            Style::default().fg(ui.palette.self_corner),
            120,
        );
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(rendered
            .iter()
            .any(|line| line.contains("│ ") && line.contains("↩ alice：第一句 @bob")));
        assert!(rendered.iter().any(|line| line == "我的问题"));
        assert!(!rendered.iter().any(|line| line == "│ 我的问题"));
    }

    #[test]
    fn markdown_formats_basic_blocks_and_inline() {
        let ui = crate::client::tui::tests::sample();
        let lines = paint_body(
            &ui,
            "# 标题\n- **重点** 与 `代码`\n> 引用",
            Style::default().fg(ui.palette.self_corner),
            120,
        );
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(rendered.iter().any(|line| line == "标题"));
        assert!(rendered
            .iter()
            .any(|line| line.contains("• 重点 与") && line.contains("代码")));
        assert!(rendered.iter().any(|line| line.contains("│ 引用")));
    }

    #[test]
    fn markdown_preserves_mention_highlight_inside_bold() {
        let ui = crate::client::tui::tests::sample();
        let lines = paint_body(
            &ui,
            "**@bob**",
            Style::default().fg(ui.palette.self_corner),
            120,
        );
        let mention = lines
            .iter()
            .flat_map(|line| line.iter())
            .find(|span| span.content.as_ref() == "@bob")
            .expect("mention span");
        assert_eq!(mention.style.fg, Some(ui.palette.mention));
        assert!(mention.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn working_line_shows_only_current_step() {
        let mut ui = crate::client::tui::tests::sample();
        ui.spin = 1;
        let line = working_line(&ui, "当前：正在调用 查询设备状态\n接下来：整理结果");
        assert_eq!(line, "◓ 正在调用 查询设备状态");
    }

    #[test]
    fn working_line_omits_recent_completed_steps() {
        let mut ui = crate::client::tui::tests::sample();
        ui.spin = 1;
        let line = working_line(
            &ui,
            "当前：正在整理结果中\n查询设备状态 · 完成（12ms）\n查询/操作 AIDE · 完成（80ms）",
        );
        assert_eq!(line, "◓ 正在整理结果中");
    }

    #[test]
    fn working_line_keeps_tool_name_and_handles_missing_current() {
        let ui = crate::client::tui::tests::sample();
        let spin = SPIN[ui.spin % SPIN.len()];
        assert_eq!(
            working_line(&ui, "当前：正在读取文件（read）\n接下来：整理"),
            format!("{spin} 正在读取文件（read）")
        );
        assert_eq!(
            working_line(&ui, "接下来：整理\n读取文件 · 完成（12ms）"),
            format!("{spin} 正在思考中")
        );
    }

    /// 测试用：整屏行（不裁视口）。
    fn all_lines(ui: &UiState, width: u16) -> Vec<Line<'static>> {
        let layout = layout(ui, width);
        layout.window(0, layout.total).lines
    }

    #[test]
    fn in_progress_without_text_does_not_create_dialogue_record() {
        let mut ui = crate::client::tui::tests::sample();
        let before: Vec<String> = all_lines(&ui, 80)
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        ui.bubbles.push(Bubble {
            job_id: Some("job-1".into()),
            scope: rumi_core::protocol::Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: "test".into(),
            text: String::new(),
            status: "当前：正在思考中".into(),
            phase: Phase::Thinking,
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        });
        let lines = all_lines(&ui, 80);
        let rendered: Vec<String> = lines
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(rendered, before);
    }

    #[test]
    fn stop_system_record_uses_red_x_prefix() {
        let mut ui = crate::client::tui::tests::sample();
        ui.bubbles = vec![Bubble {
            job_id: None,
            scope: rumi_core::protocol::Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: "job fiction-1 已停止".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1,
            tag: String::new(),
            task_id: String::new(),
        }];
        let lines = all_lines(&ui, 80);
        let rendered = lines
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("X job fiction-1 已停止"), "{rendered}");
    }

    #[test]
    fn window_matches_the_same_rows_as_the_full_layout() {
        let mut ui = crate::client::tui::tests::sample();
        for i in 0..12 {
            ui.bubbles.push(Bubble {
                job_id: Some(format!("job-{i}")),
                scope: rumi_core::protocol::Scope::Room,
                peer: None,
                kind: Kind::Llm,
                from: "bob".into(),
                text: format!("第 {i} 段：**粗体** 与 `代码`\n\n- 列表"),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000 + i as u64 * 60_000,
                tag: String::new(),
                task_id: String::new(),
            });
        }
        let layout = layout(&ui, 60);
        let full = layout.window(0, layout.total).lines;
        let plain = |lines: &[Line<'static>]| -> Vec<String> {
            lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect()
        };
        let full = plain(&full);
        for start in [0, 1, 3, 7, 10] {
            for height in [1, 5, 20] {
                let start = start.min(layout.total.saturating_sub(height));
                let window = layout.window(start, height);
                let end = (start + height).min(layout.total);
                assert_eq!(plain(&window.lines), full[start..end], "{start}/{height}");
            }
        }
    }

    /// 手工探测用：量一遍布局冷/热与视口成本，不参与常规回归。
    /// `cargo test --lib probe_layout_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_layout_cost() {
        let mut ui = crate::client::tui::tests::sample();
        for i in 0..300 {
            ui.bubbles.push(Bubble {
                job_id: Some(format!("job-{i}")),
                scope: rumi_core::protocol::Scope::Room,
                peer: None,
                kind: if i % 2 == 0 { Kind::Human } else { Kind::Llm },
                from: "bob".into(),
                text: format!("第 {i} 段：**粗体** 与 `代码`\n\n- 列表\n- 第二项\n- 第三项\n\n> 引用一行\n\n正文继续，凑多一些字，看看折行成本。"),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000 + i as u64 * 60_000,
                tag: String::new(),
                task_id: String::new(),
            });
        }
        let t = std::time::Instant::now();
        let cold = layout(&ui, 100);
        let cold_ms = t.elapsed();
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let _ = layout(&ui, 100);
        }
        let warm_ms = t.elapsed() / 20;
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let _ = cold.window(cold.total / 2, 40);
        }
        let win_ms = t.elapsed() / 20;
        println!(
            "PROBE layout cold={cold_ms:?} warm={warm_ms:?} window={win_ms:?} total={} lines",
            cold.total
        );
    }

    /// 手工探测用：对比「切视口内行」与「整段克隆再 drain」的每帧开销。
    /// `cargo test --lib probe_window_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_window_cost() {
        let big = Arc::new(Block {
            lines: (0..20_000)
                .map(|i| Line::from(format!("第{i}行，带一点正文内容好让克隆有成本")))
                .collect(),
            ask: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
        });
        let layout = Transcript {
            total: 20_000,
            blocks: vec![BlockRef {
                start: 0,
                body: Arc::clone(&big),
            }],
        };
        let t = std::time::Instant::now();
        for _ in 0..200 {
            let _ = layout.window(10_000, 40);
        }
        let now_ms = t.elapsed() / 200;
        let t = std::time::Instant::now();
        for _ in 0..200 {
            let mut lines: Vec<Line<'static>> = big.lines.iter().cloned().collect();
            lines.drain(..10_000);
            lines.truncate(40);
        }
        let old_ms = t.elapsed() / 200;
        println!("PROBE per-frame window now={now_ms:?} old={old_ms:?}");
    }

    #[test]
    fn window_slices_a_huge_block_instead_of_cloning_it() {
        // 一个气泡就能上千行；窗口取中段时不能把整段搬一遍，否则滚动每帧都跟长度成正比。
        let big = Arc::new(Block {
            lines: (0..20_000)
                .map(|i| Line::from(format!("第{i}行")))
                .collect(),
            ask: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
        });
        let layout = Transcript {
            total: 20_000,
            blocks: vec![BlockRef {
                start: 0,
                body: big,
            }],
        };
        let window = layout.window(10_000, 40);
        assert_eq!(window.lines.len(), 40);
        let first: String = window.lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(first, "第10000行");
        let last: String = window.lines[39]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(last, "第10039行");
    }

    #[test]
    fn second_frame_reuses_cached_paragraphs() {
        let mut ui = crate::client::tui::tests::sample();
        for i in 0..6 {
            ui.bubbles.push(Bubble {
                job_id: Some(format!("job-{i}")),
                scope: rumi_core::protocol::Scope::Room,
                peer: None,
                kind: Kind::Llm,
                from: "bob".into(),
                text: format!("第 {i} 段正文"),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000 + i as u64 * 60_000,
                tag: String::new(),
                task_id: String::new(),
            });
        }
        let first = all_lines(&ui, 80);
        ui.transcript_cache.reset_stats();
        let second = all_lines(&ui, 80);
        let (hits, misses) = ui.transcript_cache.stats();
        assert!(hits > 0, "{hits}/{misses}");
        assert_eq!(misses, 0, "{hits}/{misses}");
        assert_eq!(first, second);
    }

    #[test]
    fn cache_evicts_old_blocks_when_line_budget_exceeded() {
        // 长历史超出行预算时，按先后淘汰最老的段，保留离视口最近的段。
        let cache = Cache::default();
        let big = |n: usize| Block {
            lines: vec![Line::from("x"); n],
            ask: Vec::new(),
            replies: Vec::new(),
            names: Vec::new(),
            notices: Vec::new(),
        };
        let half = CACHE_LINES / 2 + 1;
        cache.body(1, || big(half));
        cache.body(2, || big(half));
        assert!(cache.hit(2).is_some());
        assert!(cache.hit(1).is_none(), "超行预算要淘汰最老的段");
    }

    #[test]
    fn changed_bubble_text_rebuilds_only_its_paragraph() {
        let mut ui = crate::client::tui::tests::sample();
        ui.bubbles.push(Bubble {
            job_id: Some("job-9".into()),
            scope: rumi_core::protocol::Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: "bob".into(),
            text: "第一版".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1_700_000_000_000,
            tag: String::new(),
            task_id: String::new(),
        });
        let before = all_lines(&ui, 80);
        ui.transcript_cache.reset_stats();
        ui.bubbles.last_mut().expect("bubble").text = "第二版".into();
        let after = all_lines(&ui, 80);
        let (_, misses) = ui.transcript_cache.stats();
        assert_eq!(misses, 1, "只重建改动的那一段");
        assert_ne!(before, after);
    }
    fn notice_bubble(text: &str, tag: &str, task_id: &str) -> Bubble {
        Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: text.into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 1,
            tag: tag.into(),
            task_id: task_id.into(),
        }
    }

    /// 带标记的通知默认收成一行；展开后能看到原文。
    #[test]
    fn tagged_notice_folds_to_one_line_and_expands() {
        let mut ui = crate::client::tui::tests::sample();
        ui.bubbles = vec![notice_bubble(
            &format!("从 bob 收到：{}", "长文本".repeat(80)),
            rumi_core::protocol::TAG_DISPATCH,
            "1a23fb0b680-357",
        )];
        let folded = layout(&ui, 100);
        assert_eq!(folded.total, 1, "折叠后应只有一行");
        ui.notice_open.insert(notice_key(&ui.bubbles[0]));
        let open = layout(&ui, 100);
        assert!(open.total > 1, "展开后要看得到原文：{}", open.total);
    }

    /// 旧历史没有 tag：按前缀回退，同样折叠；卡号从文本里认。
    #[test]
    fn legacy_notice_without_tag_still_folds() {
        let mut ui = crate::client::tui::tests::sample();
        ui.bubbles = vec![notice_bubble("已建卡 1a23fb0b680-357，结论在卡里", "", "")];
        assert!(is_notice(&ui, &ui.bubbles[0]));
        assert_eq!(layout(&ui, 100).total, 1);
        // 人类发言与 rumi 正式回答照旧整段可见
        let human = Bubble {
            kind: Kind::Human,
            from: "bob".into(),
            text: "登录态用什么存".into(),
            ..notice_bubble("登录态用什么存", "", "")
        };
        assert!(!is_notice(&ui, &human));
        // 正文像通知，但说话的是人 / rumi 正式回答：照旧整段可见。
        let human_like = Bubble {
            kind: Kind::Human,
            from: "bob".into(),
            text: "已建卡 abc，结论在卡里".into(),
            ..notice_bubble("已建卡 abc，结论在卡里", "", "")
        };
        assert!(!is_notice(&ui, &human_like), "人类发言不改可见性");
        let answer = Bubble {
            kind: Kind::Llm,
            from: "rumi".into(),
            text: "任务 1a23 有结果：全绿".into(),
            ..notice_bubble("任务 1a23 有结果：全绿", "", "")
        };
        assert!(!is_notice(&ui, &answer), "rumi 正式回答不改可见性");
        // 自己说的话哪怕带了标记也不折：那是这轮对话本身。
        let mine = Bubble {
            kind: Kind::Human,
            from: ui.name.clone(),
            text: "我自己说的".into(),
            ..notice_bubble(
                "我自己说的",
                rumi_core::protocol::TAG_ASSIGN,
                "1a23fb0b680-357",
            )
        };
        assert!(!is_notice(&ui, &mine), "自己的发言不折成通知");
        // 卡号是 job 号的旧记录（没真建卡）也不折。
        let phantom = Bubble {
            kind: Kind::Human,
            from: "bob".into(),
            text: "假的指派".into(),
            ..notice_bubble("假的指派", rumi_core::protocol::TAG_ASSIGN, "")
        };
        assert!(!is_notice(&ui, &phantom), "没卡号就不算指派");
    }

    /// 形成了卡的人类发言：默认一行「指派」，^o 展开看原文，卡号留给 `t` 跳卡。
    #[test]
    fn assign_notice_folds_one_line_and_keeps_card() {
        let mut ui = crate::client::tui::tests::sample();
        let long = format!("登录态改成 cookie {}", "细节".repeat(80));
        ui.bubbles = vec![Bubble {
            job_id: Some("msg-1".into()),
            kind: Kind::Human,
            from: "bob".into(),
            text: long.clone(),
            ..notice_bubble(&long, rumi_core::protocol::TAG_ASSIGN, "1a23fb0b680-357")
        }];
        assert!(is_notice(&ui, &ui.bubbles[0]), "带标记的发言收成一行通知");
        let text_of = |lines: Vec<Line<'static>>| -> Vec<String> {
            lines
                .into_iter()
                .map(|line| {
                    line.spans
                        .into_iter()
                        .map(|span| span.content.to_string())
                        .collect::<String>()
                })
                .collect()
        };
        let folded = text_of(all_lines(&ui, 100));
        assert_eq!(folded.len(), 1, "折叠后只占一行：{folded:?}");
        assert!(folded[0].contains("指派"), "{folded:?}");
        assert!(!folded[0].contains(&long), "折叠行只给摘要：{folded:?}");
        ui.notice_open.insert(notice_key(&ui.bubbles[0]));
        let open = text_of(all_lines(&ui, 100));
        assert!(open.len() > 1, "展开后看得到原文：{open:?}");
        assert!(open.iter().any(|line| line.contains("细节")), "展开是原文");
        assert_eq!(ui.bubbles[0].task_id, "1a23fb0b680-357", "卡号留给 t 跳卡");
    }
}
