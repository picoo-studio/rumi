//! Mulling 页的笔记段：列表与只读详情。

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use rumi_core::protocol::{Task, TaskExternalLink};

use crate::note_name::{self, prefix_badge, stem, PREFIX_SEP};
use crate::presentation::links::{dict_link_from_frontmatter, DictLink, LinkKind};
use crate::{agent::tools::note::notes_dir, ledger::local_day};

use super::paint;
use super::tasks::Action;
use super::UiState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub name: String,
    pub bytes: u64,
    pub mtime: i64,
    /// frontmatter 的 `priority:`，缺省 0；只有 R- 规则用它排序。
    pub priority: i64,
}

/// 普通笔记按本地修改日期分为今天和以前；规则和归档仍按文件名前缀分类。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    Active,
    Previous,
    Resources,
    Archive,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Filter::Active => "活跃",
            Filter::Previous => "以前",
            Filter::Resources => "规则",
            Filter::Archive => "归档",
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub entries: Vec<Entry>,
    pub selected: Option<String>,
    pub filter: Filter,
    day: Option<(i32, i32)>,
    /// 二级筛选：当前分类下按文件名的域词再收一层，`None` 表示「全部」（默认，不影响任何展示）。
    pub group: Option<String>,
    pub query: String,
    pub searching: bool,
    pub offset: usize,
    pub list: Rect,
    pub list_max: usize,
    /// 测试夹具：为 true 时 refresh 不会覆盖 entries。
    pub frozen: bool,
    /// 最近一次扫目录的总篇数（截断前）。大于 `entries` 长度说明列表被上限截断。
    pub total: usize,
    /// 搜索用正文索引：键是笔记名（不含 `.md`），值是（mtime，小写正文）。
    /// 只有查询非空时才建，刷新按 mtime 增量补齐，所以停在一个词上不会反复读盘。
    bodies: std::collections::HashMap<String, (i64, String)>,
    /// 上次扫笔记目录的时刻。列表每帧都画，扫一次要 readdir + stat 200 个文件。
    refreshed_at: Option<Instant>,
    list_request: Option<u64>,
    content_request: Option<u64>,
    content_cache: Option<(String, i64, Result<String, String>)>,
    /// 连上 hub 时读远端笔记；断开回退本机目录。
    pub remote: bool,
}

impl State {
    pub(super) fn update_day(&mut self, now_secs: i64) -> bool {
        let day = local_day(now_secs);
        if self.day == day {
            return false;
        }
        self.day = day;
        self.prune_group();
        self.reconcile_selected();
        true
    }

    pub(super) fn set_remote(&mut self, remote: bool) {
        if self.remote != remote {
            self.remote = remote;
            self.refreshed_at = None;
            self.list_request = None;
            self.content_request = None;
            self.content_cache = None;
            self.bodies.clear();
        }
    }

    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        let name = self.selected.as_deref()?;
        self.entries
            .iter()
            .find(|entry| same_note(&entry.name, name))
    }

    pub(super) fn has_search_bar(&self) -> bool {
        self.searching || !self.query.is_empty()
    }

    /// 搜索是否改变了列表范围：查询非空时分类与二级域词都不再收窄。
    pub(super) fn searching_scope(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// 目录篇数超过一次能列出的上限：列表被截断，界面要说明缺了多少。
    pub(super) fn truncated(&self) -> bool {
        self.total > self.entries.len()
    }

    /// 左栏列表区上方的头部占几行：分类标签、分组、搜索框、截断提示。
    /// `tasks.rs` 排左栏高度用同一个数，改这里不必两边对账。
    pub(super) fn header_rows(&self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let mut rows = 1; // 分类标签行（搜索时这一行换成范围提示）
        if self.has_search_bar() {
            rows += 1;
        } else if !self.groups().is_empty() {
            rows += 1;
        }
        if self.truncated() {
            rows += 1;
        }
        rows
    }

    /// 当前可见条目，按修改时间倒序。
    /// 查询为空时按分类与二级域词收窄；查询非空时**忽略**两者，全目录一起搜——
    /// 否则在「活跃」tab 下永远搜不到 R- 与 Archive- 里的关键字。
    pub(super) fn visible(&self) -> impl Iterator<Item = &Entry> {
        let filter = self.filter;
        let group = self.group.as_deref();
        let query = self.query.as_str();
        let scope = self.searching_scope();
        let bodies = &self.bodies;
        self.entries.iter().filter(move |entry| {
            if scope {
                let body = bodies.get(stem(&entry.name)).map(|(_, body)| body.as_str());
                return search_matches(query, &entry.name, body);
            }
            note_group(entry, self.day) == Some(filter)
                && group.is_none_or(|group| group_matches(group, &entry.name))
        })
    }

    /// 查询非空时把正文读进索引（按 mtime 增量）。目录扫描已按秒节流，
    /// 首次搜一遍几十篇在毫秒级，之后每次只比 mtime，不动盘。
    fn ensure_bodies(&mut self) {
        if self.remote {
            self.ensure_bodies_remote();
        } else {
            self.ensure_bodies_in(&notes_dir());
        }
    }

    /// 同上，换一个笔记目录：单测拿临时目录走同一条读盘路径，不用碰全局 `data_dir`。
    fn ensure_bodies_in(&mut self, dir: &std::path::Path) {
        if !self.searching_scope() {
            return;
        }
        let alive: std::collections::HashSet<&str> =
            self.entries.iter().map(|entry| stem(&entry.name)).collect();
        self.bodies.retain(|key, _| alive.contains(key.as_str()));
        let stale: Vec<(String, i64)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let key = stem(&entry.name);
                match self.bodies.get(key) {
                    Some((mtime, _)) if *mtime == entry.mtime => None,
                    _ => Some((key.to_string(), entry.mtime)),
                }
            })
            .collect();
        for (key, mtime) in stale {
            let Ok((_, content)) = crate::agent::tools::note::read_note(dir, &key) else {
                continue;
            };
            self.bodies.insert(key, (mtime, content.to_lowercase()));
        }
    }

    fn ensure_bodies_remote(&mut self) {
        if !self.searching_scope() {
            return;
        }
        let alive: std::collections::HashSet<&str> =
            self.entries.iter().map(|entry| stem(&entry.name)).collect();
        self.bodies.retain(|key, _| alive.contains(key.as_str()));
        let stale: Vec<(String, i64)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let key = stem(&entry.name);
                match self.bodies.get(key) {
                    Some((mtime, _)) if *mtime == entry.mtime => None,
                    _ => Some((key.to_string(), entry.mtime)),
                }
            })
            .collect();
        for (key, mtime) in stale {
            let Ok(content) = crate::agent::tools::note::read_note_for_ui(true, &key) else {
                continue;
            };
            self.bodies.insert(key, (mtime, content.to_lowercase()));
        }
    }

    /// 单篇是否命中当前搜索词：正文优先取索引，索引没有就地读一次（跳转进来时用）。
    fn matches_query(&mut self, name: &str) -> bool {
        if !self.searching_scope() {
            return true;
        }
        let key = stem(name).to_string();
        if !self.bodies.contains_key(&key) {
            let mtime = self
                .entries
                .iter()
                .find(|entry| same_note(&entry.name, name))
                .map_or(0, |entry| entry.mtime);
            if let Ok(content) = crate::agent::tools::note::read_note_for_ui(self.remote, &key) {
                self.bodies
                    .insert(key.clone(), (mtime, content.to_lowercase()));
            }
        }
        let body = self.bodies.get(&key).map(|(_, body)| body.as_str());
        search_matches(&self.query, name, body)
    }

    /// 二级筛选项：当前分类下出现两次及以上的文件名域词，`None` 打头表示「全部」。
    /// 只出现一次的域词不立标签——它们本来就聚焦，立了反而把行挤满；不足两种时返回空，
    /// 不给只有一种取值的列表占一行。
    pub(super) fn groups(&self) -> Vec<Option<String>> {
        let mut keys: Vec<(String, usize)> = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|entry| note_group(entry, self.day) == Some(self.filter))
        {
            let Some(key) = group_key(stem(&entry.name)) else {
                continue;
            };
            match keys
                .iter_mut()
                .find(|(known, _)| known.eq_ignore_ascii_case(key))
            {
                Some((_, count)) => *count += 1,
                None => keys.push((key.to_string(), 1)),
            }
        }
        keys.retain(|(_, count)| *count > 1);
        if keys.len() < 2 {
            return Vec::new();
        }
        keys.sort_by_key(|(key, _)| key.to_ascii_uppercase());
        let mut groups = vec![None];
        groups.extend(keys.into_iter().map(|(key, _)| Some(key)));
        groups
    }

    /// 域词在当前分类里还有效就留着，掉出可选集合就退回「全部」。
    fn prune_group(&mut self) {
        let Some(group) = self.group.as_deref() else {
            return;
        };
        let alive = self.groups().iter().any(|candidate| {
            candidate
                .as_deref()
                .is_some_and(|b| b.eq_ignore_ascii_case(group))
        });
        if !alive {
            self.group = None;
        }
    }

    pub(super) fn set_group(&mut self, group: Option<String>) {
        let same = match (&self.group, &group) {
            (None, None) => true,
            (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
            _ => false,
        };
        if same {
            return;
        }
        self.group = group;
        self.offset = 0;
        self.reconcile_selected();
    }

    pub(super) fn visible_entries(&self) -> Vec<Entry> {
        self.visible().cloned().collect()
    }

    pub(super) fn visible_len(&self) -> usize {
        self.visible().count()
    }

    /// 日期分类常驻；规则和归档有对应笔记才显示。
    pub(super) fn tabs(&self) -> Vec<Filter> {
        let mut tabs = vec![Filter::Active, Filter::Previous];
        for candidate in [Filter::Resources, Filter::Archive] {
            if self
                .entries
                .iter()
                .any(|entry| note_group(entry, self.day) == Some(candidate))
            {
                tabs.push(candidate);
            }
        }
        tabs
    }

    pub(super) fn set_filter(&mut self, filter: Filter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.prune_group();
        self.offset = 0;
        self.reconcile_selected();
    }

    pub(super) fn set_query(&mut self, query: String) {
        if self.query == query {
            return;
        }
        self.query = query;
        self.ensure_bodies();
        self.offset = 0;
        self.reconcile_selected();
    }

    pub(super) fn clear_search(&mut self) {
        self.searching = false;
        if !self.query.is_empty() {
            self.query.clear();
            self.offset = 0;
            self.reconcile_selected();
        }
    }

    /// 切到能看到这篇笔记的视图：从任务链接跳进来时不被当前分类或搜索词挡住。
    pub(super) fn reveal(&mut self, name: &str) {
        let mut changed = false;
        if !self.matches_query(name) {
            self.query.clear();
            self.searching = false;
            changed = true;
        }
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| same_note(&entry.name, name))
        {
            if let Some(filter) = note_group(entry, self.day) {
                if self.filter != filter {
                    self.filter = filter;
                    changed = true;
                }
            } else if !self.searching_scope() {
                // 远端时钟快于本机时，未来笔记仍可从链接打开。
                self.query = stem(name).to_string();
                changed = true;
            }
        }
        if self
            .group
            .as_deref()
            .is_some_and(|group| !group_matches(group, name))
        {
            self.group = None;
            changed = true;
        }
        if changed {
            self.offset = 0;
            self.reconcile_selected();
        }
    }

    fn replace_entries(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        sort_entries(&mut self.entries);
        if !self.tabs().contains(&self.filter) {
            self.filter = Filter::Active;
        }
        self.prune_group();
        self.ensure_bodies();
        self.reconcile_selected();
    }

    pub(super) fn reconcile_selected(&mut self) {
        let visible: Vec<String> = self.visible().map(|entry| entry.name.clone()).collect();
        if self
            .selected
            .as_ref()
            .is_some_and(|name| visible.iter().any(|candidate| same_note(candidate, name)))
        {
            return;
        }
        self.selected = visible.into_iter().next();
        self.content_cache = None;
        self.offset = 0;
    }
}

pub(super) fn same_note(left: &str, right: &str) -> bool {
    stem(left) == stem(right)
}

/// 二级筛选取的「第二个词」，也就是去掉类型标记（`P-`/`R-`/`Archive-`）之后的域词：
/// `P-cron排队跳过` → `cron`，`P-max-qa-agent集成` → `max`，
/// `Archive-自助餐-取舍表原件-01营业准备` → `自助餐`。
/// 词到下一个分隔符或首个非 ASCII 字母为止，所以中文主题不会被切成碎块。
pub(super) fn group_key(stem: &str) -> Option<&str> {
    let rest = match prefix_badge(stem) {
        Some(badge) => stem.get(badge.len() + 1..)?,
        None => stem,
    };
    let head = rest.split(PREFIX_SEP).next().unwrap_or_default();
    let ascii_end = head
        .char_indices()
        .find(|(_, c)| !c.is_ascii_alphanumeric())
        .map_or(head.len(), |(index, _)| index);
    let key = if ascii_end > 0 {
        &head[..ascii_end]
    } else {
        head
    };
    (!key.is_empty()).then_some(key)
}

/// 分类、二级域词的叠加判定：`group` 为空表示「全部」。
fn group_matches(group: &str, name: &str) -> bool {
    group_key(stem(name)).is_some_and(|key| key.eq_ignore_ascii_case(group))
}

fn note_group(entry: &Entry, today: Option<(i32, i32)>) -> Option<Filter> {
    let stem = stem(&entry.name);
    if note_name::is_rule(stem) {
        Some(Filter::Resources)
    } else if note_name::is_archived(stem) {
        Some(Filter::Archive)
    } else {
        match local_day(entry.mtime)?.cmp(&today?) {
            std::cmp::Ordering::Less => Some(Filter::Previous),
            std::cmp::Ordering::Equal => Some(Filter::Active),
            std::cmp::Ordering::Greater => None,
        }
    }
}

/// 搜索词判定：忽略大小写，空白分词后**任一命中**即算。
/// 取 OR 不取 AND：搜索是「找回来」不是「筛下去」，多加一个词只会更宽，
/// 不会把已经看到的条目挤掉。命中范围含文件名与正文——关键字常常只写在正文里。
/// 搜索行的范围提示与这条语义一一对应，改语义要同步改提示文案。
fn search_matches(query: &str, name: &str, body: Option<&str>) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let hay = stem(name).to_lowercase();
    trimmed.split_whitespace().any(|token| {
        let token = token.to_lowercase();
        hay.contains(&token) || body.is_some_and(|body| body.contains(&token))
    })
}

/// 顺序与 `rumi_note list` 同一套：R- 规则按权重高→低（同权按名），其余按修改时间新→旧。
fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        crate::agent::tools::note::order_notes(
            (stem(&a.name), a.priority, a.mtime),
            (stem(&b.name), b.priority, b.mtime),
        )
    });
}

pub(super) fn format_local(secs: i64) -> String {
    let ts = crate::ledger::format_ts(secs.max(0) as u64 * 1000);
    if ts.len() >= 16 {
        ts[..16].to_string()
    } else {
        ts
    }
}

fn format_list_time(secs: i64) -> String {
    let ts = format_local(secs);
    if ts.len() >= 16 {
        ts[5..16].to_string()
    } else {
        ts
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} 字节")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// 列表每帧都要画，目录扫描按秒节流：一次 readdir + 200 个 stat，外加 R- 篇的
/// priority 要读正文，实测 2–6ms；逐帧扫的话光滚一个列表就吃掉一个核。
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// 这一帧要不要扫目录：冻结的（测试夹具）与刚扫过的都跳过。
fn scan_due(state: &State) -> bool {
    !state.frozen
        && state
            .refreshed_at
            .is_none_or(|at| at.elapsed() >= SCAN_INTERVAL)
}

pub(super) fn refresh(state: &mut State) {
    state.update_day((rumi_core::protocol::now_ms() / 1000) as i64);
    if !scan_due(state) {
        return;
    }
    state.refreshed_at = Some(Instant::now());
    state.list_request = None;
    let (notes, total) = match crate::agent::tools::note::list_notes_for_ui(state.remote) {
        Ok(pair) => pair,
        Err(_) => return,
    };
    apply_list(state, notes, total);
}

fn apply_list(state: &mut State, notes: Vec<crate::agent::tools::note::NoteEntry>, total: usize) {
    state.total = total;
    let entries = notes
        .into_iter()
        .map(|entry| Entry {
            name: entry.name,
            bytes: entry.bytes,
            mtime: entry.mtime,
            priority: entry.priority,
        })
        .collect();
    if state.entries != entries {
        state.replace_entries(entries);
    }
}

pub(super) enum Loaded {
    List(
        u64,
        Result<(Vec<crate::agent::tools::note::NoteEntry>, usize), String>,
    ),
    Content(u64, String, i64, Result<String, String>),
}

fn request_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn request_visible(
    state: &mut State,
    fetch_content: bool,
    tx: &tokio::sync::mpsc::UnboundedSender<super::Note>,
) {
    let remote = state.remote;
    if scan_due(state) && state.list_request.is_none() && !state.searching_scope() {
        state.refreshed_at = Some(Instant::now());
        let id = request_id();
        state.list_request = Some(id);
        let tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = crate::agent::tools::note::list_notes_for_ui(remote);
            let _ = tx.send(super::Note::Notes(Loaded::List(id, result)));
        });
    }
    if fetch_content && state.content_request.is_none() && state.list_request.is_none() {
        if let Some(entry) = state
            .selected_entry()
            .filter(|entry| cached_content(state, entry).is_none())
        {
            let name = entry.name.clone();
            let mtime = entry.mtime;
            let id = request_id();
            state.content_request = Some(id);
            let tx = tx.clone();
            tokio::task::spawn_blocking(move || {
                let result = crate::agent::tools::note::read_note_for_ui(remote, stem(&name));
                let _ = tx.send(super::Note::Notes(Loaded::Content(id, name, mtime, result)));
            });
        }
    }
}

pub(super) fn apply_loaded(state: &mut State, loaded: Loaded) {
    match loaded {
        Loaded::List(id, result) if state.list_request == Some(id) => {
            state.list_request = None;
            state.refreshed_at = Some(Instant::now());
            match result {
                Ok((notes, total)) if !state.searching_scope() => apply_list(state, notes, total),
                Ok(_) => {}
                Err(error) => crate::log_err_here(&format!("刷新笔记列表失败：{error}")),
            }
        }
        Loaded::Content(id, name, mtime, result) if state.content_request == Some(id) => {
            state.content_request = None;
            if state
                .selected_entry()
                .is_some_and(|entry| same_note(&entry.name, &name) && entry.mtime == mtime)
            {
                state.content_cache = Some((name, mtime, result));
            }
        }
        _ => {}
    }
}

/// 刚写完、刚点开某篇笔记这类必须看到新结果的调用，跳过节流。
pub(super) fn refresh_now(state: &mut State) {
    state.refreshed_at = None;
    refresh(state);
}

pub(super) fn linked_notes(task: &Task) -> Vec<&TaskExternalLink> {
    task.external_links
        .iter()
        .filter(|link| link.kind.eq_ignore_ascii_case("note"))
        .collect()
}

pub(super) fn related_tasks<'a>(records: &'a [Task], note: &str) -> Vec<&'a Task> {
    records
        .iter()
        .filter(|task| {
            task.external_links
                .iter()
                .any(|link| link.kind.eq_ignore_ascii_case("note") && same_note(&link.r#ref, note))
        })
        .collect()
}

pub(super) fn note_label(link: &TaskExternalLink) -> String {
    let label = link.label.trim();
    if !label.is_empty() && !label.eq_ignore_ascii_case(&format!("note:{}", link.r#ref)) {
        return label.to_string();
    }
    stem(&link.r#ref).to_string()
}

/// 详情里正开着的笔记：点链接时拿它当「从哪篇点进来的」。
pub(super) fn active_note(ui: &UiState) -> Option<String> {
    ui.tasks.notes.selected.clone()
}

pub(super) fn selected_note_reference(ui: &UiState) -> Option<String> {
    if !super::tasks::notes_chat_mode(ui) || ui.tasks.focus != super::tasks::ListFocus::Notes {
        return None;
    }
    if let Some(entry) = ui.tasks.notes.selected_entry() {
        return Some(stem(&entry.name).to_string());
    }
    ui.tasks
        .notes
        .selected
        .as_deref()
        .map(stem)
        .map(str::to_string)
}

/// 任务卡上是否已经登记了指向这篇笔记的 kind=note 链接。
pub(super) fn has_note_link(task: &Task, note: &str) -> bool {
    task.external_links
        .iter()
        .any(|link| link.kind.eq_ignore_ascii_case("note") && same_note(&link.r#ref, note))
}

/// 笔记里点开任务时把这条关系写进任务卡：写盘走 CLI 同一条 task_ops 路径。
pub(super) fn link_note_to_task(
    dir: &std::path::Path,
    task_id: &str,
    note: &str,
) -> Result<(), String> {
    crate::task_ops::link_task(
        dir,
        task_id,
        "note",
        note,
        None,
        Some(format!("note:{note}")),
    )
    .map(|_| ())
}

/// 写盘成功后同步本地记录：任务卡的「相关笔记」与正文链接颜色立刻跟上，不等 hub 回推。
pub(super) fn attach_note_link(records: &mut [Task], task_id: &str, note: &str) {
    let Some(task) = records.iter_mut().find(|task| task.id == task_id) else {
        return;
    };
    if has_note_link(task, note) {
        return;
    }
    task.external_links.push(TaskExternalLink {
        kind: "note".into(),
        r#ref: note.to_string(),
        open: format!("rumi task show {task_id}"),
        label: format!("note:{note}"),
    });
}

fn cached_content<'a>(state: &'a State, entry: &Entry) -> Option<&'a Result<String, String>> {
    state
        .content_cache
        .as_ref()
        .filter(|(name, mtime, _)| same_note(name, &entry.name) && *mtime == entry.mtime)
        .map(|(_, _, result)| result)
}

/// 笔记分类标签行：默认「活跃」，更早的普通笔记在「以前」。
/// 交给 tasks::draw_filter_row 画，和 Tasks 筛选行同一标题、同一列宽、同一翻页行为。
fn draw_filters(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let tabs = ui.tasks.notes.tabs();
    let titles: Vec<&str> = tabs.iter().map(|filter| filter.label()).collect();
    let selected = tabs
        .iter()
        .position(|filter| *filter == ui.tasks.notes.filter)
        .unwrap_or(0);
    super::tasks::draw_filter_row(frame, ui, area, "分类", &titles, selected, &|index| {
        Action::NoteFilter(tabs[index])
    });
}

/// 搜索时的分类行：分类 tab 被忽略，这一行把搜索范围与分词口径写明，
/// 免得用户以为结果被当前 tab 夹住、或者以为少了一个词是丢数据。
fn draw_scope_hint(frame: &mut Frame, ui: &UiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let text = fit_plain(
        "  搜索：全部分类 · 正文亦匹配 · 空格分词任一命中",
        area.width as usize,
    );
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(ui.palette.dim)),
        area,
    );
}

/// 目录篇数超过一次能列出的上限：把截断明说出来，别让人以为笔记被删了。
fn draw_truncated_hint(frame: &mut Frame, ui: &UiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let notes = &ui.tasks.notes;
    let text = fit_plain(
        &format!(
            "目录共 {} 篇，列表只含前 {} 篇；归档或清理旧笔记后重试",
            notes.total,
            notes.entries.len()
        ),
        area.width as usize,
    );
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(ui.palette.gold)),
        area,
    );
}

/// 二级筛选行：当前分类下按域词（文件名第二个词）细分，默认「全部」。
/// 与分类行同构，只是标签换成了域词。
fn draw_groups(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let groups = ui.tasks.notes.groups();
    if groups.is_empty() {
        return;
    }
    let titles: Vec<&str> = groups
        .iter()
        .map(|group| group.as_deref().unwrap_or("全部"))
        .collect();
    let group = ui.tasks.notes.group.as_deref();
    let selected = groups
        .iter()
        .position(|candidate| match (candidate.as_deref(), group) {
            (None, None) => true,
            (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
            _ => false,
        })
        .unwrap_or(0);
    let groups_for_action = groups.clone();
    super::tasks::draw_filter_row(frame, ui, area, "分组", &titles, selected, &|index| {
        Action::NoteGroup(groups_for_action[index].clone())
    });
}

fn draw_search_bar(frame: &mut Frame, ui: &UiState, area: Rect, focused: bool) {
    if area.is_empty() {
        return;
    }
    let active = focused && ui.tasks.notes.searching;
    let prefix_style = if active {
        Style::default()
            .fg(ui.palette.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ui.palette.dim)
    };
    let text_style = if active {
        Style::default().fg(ui.palette.mist)
    } else {
        Style::default().fg(ui.palette.dim)
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled("/ ", prefix_style),
        Span::styled(ui.tasks.notes.query.clone(), text_style),
    ];
    if active {
        spans.push(Span::styled("▏", prefix_style));
    } else if !ui.tasks.notes.query.is_empty() {
        spans.push(Span::styled(
            "  Esc 清除",
            Style::default().fg(ui.palette.dim),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(super) fn draw_list(frame: &mut Frame, ui: &mut UiState, area: Rect, focused: bool) {
    ui.tasks.notes.list = Rect::default();
    if area.is_empty() {
        ui.tasks.notes.list_max = 0;
        ui.tasks.notes.offset = 0;
        return;
    }
    // 有笔记时首行给分类标签（搜索时这一行换成范围提示），可分组的域词不止一个时再占一行，
    // 搜索激活或有关键字时再占一行，截断时再占一行，列表落在剩下的行里。
    let has_notes = !ui.tasks.notes.entries.is_empty();
    let searching = ui.tasks.notes.searching_scope();
    let mut body = if has_notes && area.height > 1 {
        if searching {
            draw_scope_hint(frame, ui, Rect { height: 1, ..area });
        } else {
            draw_filters(frame, ui, Rect { height: 1, ..area });
        }
        Rect {
            y: area.y.saturating_add(1),
            height: area.height.saturating_sub(1),
            ..area
        }
    } else {
        area
    };
    // 搜索框激活时分组行让位：那几行列宽优先级给输入，搜完 Esc 就回来了。
    if body.height > 1 && !ui.tasks.notes.has_search_bar() && !ui.tasks.notes.groups().is_empty() {
        draw_groups(frame, ui, Rect { height: 1, ..body });
        body = Rect {
            y: body.y.saturating_add(1),
            height: body.height.saturating_sub(1),
            ..body
        };
    }
    if has_notes && ui.tasks.notes.has_search_bar() && body.height > 1 {
        draw_search_bar(frame, ui, Rect { height: 1, ..body }, focused);
        body = Rect {
            y: body.y.saturating_add(1),
            height: body.height.saturating_sub(1),
            ..body
        };
    }
    if has_notes && ui.tasks.notes.truncated() && body.height > 1 {
        draw_truncated_hint(frame, ui, Rect { height: 1, ..body });
        body = Rect {
            y: body.y.saturating_add(1),
            height: body.height.saturating_sub(1),
            ..body
        };
    }
    let width = body.width.saturating_sub(paint::SCROLLBAR_RESERVE) as usize;
    let entries = ui.tasks.notes.visible_entries();
    if entries.is_empty() {
        ui.tasks.notes.offset = 0;
        ui.tasks.notes.list_max = 0;
        ui.tasks.notes.list = body;
        let empty_text = if !ui.tasks.notes.query.trim().is_empty() {
            "无匹配笔记（Esc 清除）"
        } else if ui.tasks.notes.filter == Filter::Active {
            "今天暂无笔记"
        } else {
            "暂无笔记"
        };
        frame.render_widget(
            Paragraph::new(empty_text).style(Style::default().fg(ui.palette.dim)),
            body,
        );
        return;
    }
    let height = body.height as usize;
    let selected = ui.tasks.notes.selected.clone();
    let selected_row = entries
        .iter()
        .position(|entry| {
            selected
                .as_deref()
                .is_some_and(|name| same_note(&entry.name, name))
        })
        .unwrap_or(0);
    if focused {
        let st = &mut ui.tasks.notes;
        if selected_row <= st.offset {
            st.offset = selected_row;
        } else if selected_row >= st.offset.saturating_add(height) {
            st.offset = selected_row.saturating_sub(height.saturating_sub(1));
        }
    }
    ui.tasks.notes.list_max = entries.len().saturating_sub(height);
    ui.tasks.notes.offset = ui.tasks.notes.offset.min(ui.tasks.notes.list_max);
    ui.tasks.notes.list = body;
    let offset = ui.tasks.notes.offset;
    let mut lines = Vec::new();
    for (i, entry) in entries.iter().skip(offset).take(height).enumerate() {
        let is_selected = focused
            && selected
                .as_deref()
                .is_some_and(|name| same_note(&entry.name, name));
        let style = if is_selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(ui.palette.mist)
        };
        let mark = if is_selected { "› " } else { "  " };
        let display = stem(&entry.name);
        let badge = prefix_badge(display);
        // 规则列的排序键是权重，右侧就显示权重；改一个字不再让整列换位。
        let time = if note_name::is_rule(display) {
            format!("#{}", entry.priority)
        } else {
            format_list_time(entry.mtime)
        };
        let time_w = unicode_width::UnicodeWidthStr::width(time.as_str());
        let mark_w = unicode_width::UnicodeWidthStr::width(mark);
        // 搜索跨全分类，徽标位置换成明确的分类标签，一眼看出这条来自哪一类。
        let badge_text = if searching {
            note_group(entry, ui.tasks.notes.day)
                .map(|filter| format!("{} ", filter.label()))
                .unwrap_or_default()
        } else {
            badge.map(|b| format!("{b} ")).unwrap_or_default()
        };
        let badge_w = unicode_width::UnicodeWidthStr::width(badge_text.as_str());
        let name_budget = width.saturating_sub(mark_w + badge_w + time_w + 1).max(1);
        let name = fit_plain(display, name_budget);
        let used =
            mark_w + badge_w + unicode_width::UnicodeWidthStr::width(name.as_str()) + 1 + time_w;
        let pad = " ".repeat(width.saturating_sub(used));
        let mut spans = vec![Span::styled(mark.to_string(), style)];
        if !badge_text.is_empty() {
            spans.push(Span::styled(
                badge_text,
                if is_selected {
                    style
                } else {
                    Style::default().fg(ui.palette.dim)
                },
            ));
        }
        spans.push(Span::styled(name, style));
        spans.push(Span::raw(pad));
        spans.push(Span::styled(
            format!(" {time}"),
            if is_selected {
                style
            } else {
                Style::default().fg(ui.palette.dim)
            },
        ));
        let line_area = Rect {
            y: body.y + i as u16,
            height: 1,
            width: body.width.saturating_sub(paint::SCROLLBAR_RESERVE),
            ..body
        };
        ui.tasks.hits.push((
            line_area,
            super::tasks::Action::JumpNote(entry.name.clone()),
        ));
        lines.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: body.width.saturating_sub(paint::SCROLLBAR_RESERVE),
            ..body
        },
    );
    paint::scrollbar(frame, body, entries.len(), offset, &ui.palette);
}

pub(super) fn draw_detail(frame: &mut Frame, ui: &mut UiState, area: Rect, records: &[Task]) {
    if area.is_empty() {
        return;
    }
    // 笔记详情没有底部动作：回对话统一走 tab（状态栏有提示），不占 footer 行。
    let shell = super::detail::Shell::open(frame, area, false);
    let Some(entry) = ui.tasks.notes.selected_entry().cloned() else {
        super::detail::empty(frame, ui, shell.body, "暂无笔记");
        return;
    };
    let width = shell.body.width.max(1) as usize;
    let content = match cached_content(&ui.tasks.notes, &entry) {
        Some(Ok(text)) => text.clone(),
        Some(Err(error)) => format!("无法读取笔记：{error}"),
        None => {
            super::detail::empty(frame, ui, shell.body, "正在读取笔记…");
            return;
        }
    };
    let head = Style::default()
        .fg(ui.palette.mist)
        .add_modifier(Modifier::BOLD);
    let meta = Style::default().fg(ui.palette.dim);
    let mut lines = vec![
        Line::from(Span::styled(stem(&entry.name).to_string(), head)),
        Line::from(Span::styled(
            format!(
                "{}更新 {} · {}",
                if note_name::is_rule(stem(&entry.name)) {
                    format!("权重 #{} · ", entry.priority)
                } else {
                    String::new()
                },
                format_local(entry.mtime),
                format_bytes(entry.bytes)
            ),
            meta,
        )),
        Line::default(),
    ];
    // frontmatter 的 links：显式登记的跳转入口，按 `<kind> <ref>` 解析，认不出的 kind 忽略。
    let mut front_hits: Vec<(usize, u16, u16, DictLink)> = Vec::new();
    let declared: Vec<DictLink> = crate::agent::tools::note::note_links(&content)
        .into_iter()
        .filter_map(|(kind, target)| dict_link_from_frontmatter(&kind, &target))
        .collect();
    if !declared.is_empty() {
        lines.push(super::detail::section_header("链接", &ui.palette));
        for link in declared {
            let row = lines.len();
            let text = format!("› {}", dict_link_label(&link));
            let cell_width =
                unicode_width::UnicodeWidthStr::width(text.as_str()).min(u16::MAX as usize) as u16;
            lines.push(Line::from(Span::styled(
                text,
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::UNDERLINED),
            )));
            front_hits.push((row, 0, cell_width, link));
        }
        lines.push(Line::default());
    }
    let linked = linked_task_ids(records, &entry.name);
    let mut body: Vec<Line<'static>> = Vec::new();
    let mut link_rows: Vec<(usize, u16, u16, DictLink)> = Vec::new();
    let mut option_rows: std::collections::BTreeMap<usize, Vec<OptionRow>> = Default::default();
    for line in super::markdown::paint_markdown_with(
        ui,
        &content,
        Style::default().fg(ui.palette.mist),
        width,
        ui.note_links,
    ) {
        if line.spans.is_empty() {
            body.push(Line::default());
            continue;
        }
        // 折行时把链接一起带走：正文里的 AVG 式链接折成几行也逐段可点。
        for mut row in paint::wrap_spans_links_hanging(line.spans, line.links, width, line.hang) {
            let row_index = body.len();
            recolor_links(ui, records, &linked, &mut row);
            for (col, cell_width, link) in link_cells(&row) {
                if let Some(rows) = pending_options(ui, records, &link, width) {
                    option_rows.entry(row_index).or_default().extend(rows);
                }
                link_rows.push((row_index, col, cell_width, link));
            }
            body.push(Line::from(row.spans));
        }
    }
    // 待决选项整行插在对应链接下面；顺带记下正文行号 -> 最终行号，命中矩形才好换算。
    let mut row_map: Vec<usize> = Vec::with_capacity(body.len());
    let mut option_hits: Vec<(usize, u16, u16, super::term_links::TermTarget)> = Vec::new();
    for (index, line) in body.into_iter().enumerate() {
        row_map.push(lines.len());
        lines.push(line);
        for option in option_rows.remove(&index).unwrap_or_default() {
            let row = lines.len();
            lines.push(option.line);
            option_hits.push((row, option.col, option.width, option.target));
        }
    }
    let mut related_hits = Vec::new();
    let related = related_tasks(records, &entry.name);
    if !related.is_empty() {
        lines.push(Line::default());
        lines.push(super::detail::section_header("相关任务", &ui.palette));
        for task in related {
            let title = task
                .title
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
                .unwrap_or(&task.id);
            let row_index = lines.len();
            let text = format!("› {title}");
            lines.push(Line::from(Span::styled(
                text,
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::UNDERLINED),
            )));
            related_hits.push((row_index, task.id.clone()));
        }
    }
    let mut scroll = ui.tasks.detail_scroll;
    let painted = shell.paint(frame, ui, &mut scroll, Vec::new(), lines, None);
    ui.tasks.detail_scroll = scroll;
    let view = painted.body.height as usize;
    for (row, col, cell_width, target) in option_hits {
        let Some(&first) = painted.row_of.get(row) else {
            continue;
        };
        if first < painted.start || first >= painted.start.saturating_add(view) {
            continue;
        }
        ui.tasks.hits.push((
            Rect {
                x: painted.body.x.saturating_add(col),
                y: painted.body.y + (first - painted.start) as u16,
                width: cell_width,
                height: 1,
            },
            super::tasks::Action::NoteAnswer(target),
        ));
    }
    for (row, col, cell_width, link) in link_rows {
        let Some(&index) = row_map.get(row) else {
            continue;
        };
        let Some(&first) = painted.row_of.get(index) else {
            continue;
        };
        if first < painted.start || first >= painted.start.saturating_add(view) {
            continue;
        }
        ui.tasks.hits.push((
            Rect {
                x: painted.body.x.saturating_add(col),
                y: painted.body.y + (first - painted.start) as u16,
                width: cell_width,
                height: 1,
            },
            super::tasks::Action::DictLink(link),
        ));
    }
    for (row, col, cell_width, link) in front_hits {
        let Some(&first) = painted.row_of.get(row) else {
            continue;
        };
        if first < painted.start || first >= painted.start.saturating_add(view) {
            continue;
        }
        ui.tasks.hits.push((
            Rect {
                x: painted.body.x.saturating_add(col),
                y: painted.body.y + (first - painted.start) as u16,
                width: cell_width,
                height: 1,
            },
            super::tasks::Action::DictLink(link),
        ));
    }
    for (row, task_id) in related_hits {
        let Some(&first) = painted.row_of.get(row) else {
            continue;
        };
        if first < painted.start || first >= painted.start.saturating_add(view) {
            continue;
        }
        ui.tasks.hits.push((
            Rect {
                y: painted.body.y + (first - painted.start) as u16,
                height: 1,
                width: painted.body.width,
                ..painted.body
            },
            super::tasks::Action::JumpTask(task_id),
        ));
    }
}

/// 一条登记链接在笔记页上的短标签：一眼看出跳到哪，不把整条网址铺出来。
fn dict_link_label(link: &DictLink) -> String {
    match &link.kind {
        LinkKind::Note => format!("笔记 {}", link.target),
        LinkKind::Task => format!("任务 {}", link.target),
        LinkKind::Url | LinkKind::External => link.target.clone(),
        LinkKind::Cmd => format!("命令 {}", link.target),
        LinkKind::ExecutorActionConfirm => "确认执行".into(),
        LinkKind::Other(kind) => format!("{kind} {}", link.target),
    }
}

/// 折行后插进正文的一行待决选项：整行文本 + 可点区间 + 点击目标。
struct OptionRow {
    line: Line<'static>,
    col: u16,
    width: u16,
    target: super::term_links::TermTarget,
}

/// 任务卡上已经登记了哪些任务指向这篇笔记，用来给正文链接换色。
fn linked_task_ids(records: &[Task], note: &str) -> std::collections::HashSet<String> {
    related_tasks(records, note)
        .into_iter()
        .map(|task| task.id.clone())
        .collect()
}

/// 链接指向的任务 id：笔记/任务两种链接都按「先 id、再标题整串」解析。
fn link_task_id(records: &[Task], link: &DictLink) -> Option<String> {
    match &link.kind {
        LinkKind::Task | LinkKind::Note => records
            .iter()
            .find(|task| super::tasks::matches_link_target(task, &link.target))
            .map(|task| task.id.clone()),
        _ => None,
    }
}

/// 已登记到任务卡的链接换金色：一眼看出这条关系已经记进任务。
fn recolor_links(
    ui: &UiState,
    records: &[Task],
    linked: &std::collections::HashSet<String>,
    row: &mut paint::LinkedRow<DictLink>,
) {
    for (span, link) in row.spans.iter_mut().zip(row.links.iter()) {
        let Some(link) = link else {
            continue;
        };
        let Some(id) = link_task_id(records, link) else {
            continue;
        };
        if linked.contains(&id) {
            span.style.fg = Some(ui.palette.gold);
        }
    }
}

/// 链接指向「等你回答」的任务时，在它下面直接把选项摆出来（AVG 式），点了就作答。
/// 危险选项仍走词条点击那套 Enter 确认，这里只负责把选项摆到正文里。
fn pending_options(
    ui: &UiState,
    records: &[Task],
    link: &DictLink,
    width: usize,
) -> Option<Vec<OptionRow>> {
    let id = link_task_id(records, link)?;
    let task = records.iter().find(|task| task.id == id)?;
    let confirmation = super::task_view::pending_confirmation(task)?;
    if task.from != ui.name {
        return None;
    }
    let question = &confirmation.question;
    if question.options.is_empty() {
        return None;
    }
    let indent = 2u16;
    let budget = width.saturating_sub(indent as usize + 12).max(8);
    let mut rows = Vec::new();
    for option in &question.options {
        let is_default = question.default_option.as_deref() == Some(option.id.as_str());
        let marker = if is_default { "▸ " } else { "· " };
        let label = fit_plain(option.label.trim(), budget);
        let text = format!("{}{marker}{label}", " ".repeat(indent as usize));
        let text_width = unicode_width::UnicodeWidthStr::width(text.as_str()) as u16;
        let mut spans = vec![Span::styled(
            text,
            super::term_links::option_style(ui, false, is_default),
        )];
        let cost = option.cost.trim();
        if !cost.is_empty() {
            spans.push(Span::styled(
                format!("（{cost}）"),
                Style::default().fg(ui.palette.dim),
            ));
        }
        rows.push(OptionRow {
            line: Line::from(spans),
            col: indent,
            width: text_width.saturating_sub(indent),
            target: super::term_links::TermTarget {
                task_id: task.id.clone(),
                question_id: question.id.clone(),
                version: question.version.clone(),
                kind: super::term_links::TermKind::Option,
                option_id: Some(option.id.clone()),
                explanation_id: None,
                task_title: task.title.clone(),
                question_title: question.title.clone(),
            },
        });
    }
    Some(rows)
}

/// 折行后一行里各段链接的列区间；笔记详情用它换算点击命中矩形。
pub(super) fn link_cells(row: &paint::LinkedRow<DictLink>) -> Vec<(u16, u16, DictLink)> {
    let mut cells = Vec::new();
    let mut col = 0u16;
    for (span, link) in row.spans.iter().zip(row.links.iter()) {
        let span_width = paint::span_width(std::slice::from_ref(span)) as u16;
        if let Some(link) = link {
            if span_width > 0 {
                cells.push((col, span_width, link.clone()));
            }
        }
        col = col.saturating_add(span_width);
    }
    cells
}

fn fit_plain(text: &str, max: usize) -> String {
    if unicode_width::UnicodeWidthStr::width(text) <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch)
            .unwrap_or(0)
            .max(1);
        if width + cw > max {
            break;
        }
        out.push(ch);
        width += cw;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, mtime: i64) -> Entry {
        Entry {
            name: name.to_string(),
            bytes: 0,
            mtime,
            priority: 0,
        }
    }

    /// 直接摆字段、不走 refresh/set_query：那两个会读真实笔记目录，单测不碰盘。
    fn state(entries: Vec<Entry>) -> State {
        let mut st = State::default();
        st.day = local_day(10);
        st.total = entries.len();
        st.entries = entries;
        sort_entries(&mut st.entries);
        st.reconcile_selected();
        st
    }

    #[test]
    fn ordinary_notes_move_to_previous_at_local_midnight() {
        let day = local_day(86_400);
        let (mut before, mut after) = (0, 86_400);
        while after - before > 1 {
            let mid = (before + after) / 2;
            if local_day(mid) == day {
                after = mid;
            } else {
                before = mid;
            }
        }
        let mut st = state(vec![
            entry("P-午夜前.md", before),
            entry("A-午夜后.md", after),
            entry("R-规则.md", before),
            entry("Archive-归档.md", after),
        ]);
        st.update_day(before);
        assert_eq!(names(&st), ["P-午夜前.md"]);
        assert_eq!(st.selected.as_deref(), Some("P-午夜前.md"));

        assert!(st.update_day(after));
        assert_eq!(names(&st), ["A-午夜后.md"]);
        assert_eq!(st.selected.as_deref(), Some("A-午夜后.md"));
        assert_eq!(
            st.tabs(),
            [
                Filter::Active,
                Filter::Previous,
                Filter::Resources,
                Filter::Archive
            ]
        );
        st.set_filter(Filter::Previous);
        assert_eq!(names(&st), ["P-午夜前.md"]);
        st.set_filter(Filter::Resources);
        assert_eq!(names(&st), ["R-规则.md"]);
        st.set_filter(Filter::Archive);
        assert_eq!(names(&st), ["Archive-归档.md"]);
    }

    #[test]
    fn linked_older_note_opens_previous_filter() {
        let mut st = state(vec![entry("P-旧记录.md", 10), entry("P-今日.md", 172_810)]);
        st.update_day(172_810);
        assert_eq!(names(&st), ["P-今日.md"]);
        st.reveal("P-旧记录");
        assert_eq!(st.filter, Filter::Previous);
        assert_eq!(names(&st), ["P-旧记录.md"]);
    }

    fn body(st: &mut State, name: &str, text: &str) {
        let mtime = st
            .entries
            .iter()
            .find(|entry| same_note(&entry.name, name))
            .map_or(0, |entry| entry.mtime);
        st.bodies
            .insert(stem(name).to_string(), (mtime, text.to_string()));
    }

    fn names(st: &State) -> Vec<String> {
        st.visible().map(|entry| entry.name.clone()).collect()
    }

    #[test]
    fn mulling_ignores_note_results_from_the_previous_source() {
        let mut st = state(vec![entry("P-demo.md", 10)]);
        st.selected = Some("P-demo".into());
        let list = request_id();
        let content = request_id();
        st.list_request = Some(list);
        st.content_request = Some(content);
        st.set_remote(true);

        apply_loaded(&mut st, Loaded::List(list, Ok((Vec::new(), 0))));
        apply_loaded(
            &mut st,
            Loaded::Content(content, "P-demo.md".into(), 10, Ok("old".into())),
        );
        assert_eq!(names(&st), ["P-demo.md"]);
        assert!(cached_content(&st, st.selected_entry().unwrap()).is_none());

        let current = request_id();
        st.content_request = Some(current);
        apply_loaded(
            &mut st,
            Loaded::Content(current, "P-demo.md".into(), 10, Ok("new".into())),
        );
        assert_eq!(
            cached_content(&st, st.selected_entry().unwrap()),
            Some(&Ok("new".into()))
        );
    }

    #[test]
    fn mulling_draws_while_note_content_is_pending() {
        use ratatui::backend::TestBackend;

        let mut ui = super::super::state::bare("tester");
        super::super::tasks::set_page(&mut ui, super::super::tasks::Page::Tasks);
        ui.tasks.focus = super::super::tasks::ListFocus::Notes;
        ui.tasks.notes = state(vec![entry("P-demo.md", 10)]);
        ui.tasks.notes.selected = Some("P-demo".into());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(207, 50)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .filter(|cell| cell.symbol() != " ")
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("正在读取笔记…"), "{rendered}");
    }

    /// 笔记详情＋对话的渲染夹具：选中一篇笔记并缓存正文，frozen 保证不读盘。
    fn detail_chat_ui(body: &str) -> UiState {
        let mut ui = super::super::state::bare("tester");
        super::super::tasks::set_page(&mut ui, super::super::tasks::Page::Tasks);
        ui.tasks.focus = super::super::tasks::ListFocus::Notes;
        let mut st = state(vec![entry("P-demo.md", 10)]);
        st.frozen = true;
        st.selected = Some("P-demo".into());
        st.content_cache = Some(("P-demo.md".into(), 10, Ok(body.to_string())));
        ui.tasks.notes = st;
        super::super::tasks::horizontal_pane_key(&mut ui, false);
        ui
    }

    /// 对话正文两侧各留 3 列：左邻笔记滚动条，右邻对话滚动条（滚动条占最右列）。
    #[test]
    fn notes_detail_chat_text_gaps_are_three_columns() {
        use ratatui::backend::TestBackend;

        let mut ui = detail_chat_ui(&"笔记正文一行\n".repeat(800));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(207, 50)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        // 207 列按 127/80 分栏：笔记滚动条贴第 126 列，对话列从 127 开始。
        let chat_x = 127u16;
        let pad = paint::NOTES_CHAT_PAD_LEFT;
        assert_eq!(ui.transcript_origin, (chat_x + pad, 3));
        assert_eq!(
            ui.transcript_size,
            (80 - pad - paint::NOTES_CHAT_SCROLLBAR_RESERVE, 41)
        );
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(chat_x - 1, 3)].symbol(), "│", "笔记滚动条应在场");
        for x in chat_x..(chat_x + pad) {
            assert_eq!(buf[(x, 3)].symbol(), " ", "笔记滚动条与对话正文之间应留白 {x}");
        }
        let text_right = chat_x + pad + ui.transcript_size.0;
        for x in text_right..206 {
            assert_eq!(buf[(x, 3)].symbol(), " ", "对话正文与右侧滚动条之间应留白 {x}");
        }
        assert_eq!(buf[(206, 3)].symbol(), "│", "对话滚动条应贴最右列");
    }

    /// 输入框贯穿整宽（同 current 页）：上下分割线通栏对齐，右缘正好落在对话滚动条列。
    #[test]
    fn notes_detail_chat_composer_spans_full_width_like_current() {
        use ratatui::backend::TestBackend;

        let mut ui = detail_chat_ui("笔记正文");
        ui.input = "hello".into();
        ui.cursor = 5;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(207, 50)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let buf = terminal.backend().buffer();
        // 底栏 4 行：分割线 / 输入 / 分割线 / 提示。两条分割线都铺满 207 列。
        for x in 0..207u16 {
            assert_eq!(buf[(x, 46)].symbol(), "─", "上分割线 {x}");
            assert_eq!(buf[(x, 48)].symbol(), "─", "下分割线 {x}");
        }
        assert_eq!(buf[(0, 47)].symbol(), "❯", "输入框应从左缘开始");
        assert_eq!(buf[(206, 3)].symbol(), "│", "对话滚动条应贴最右列");
        // 对话列里不再画私有分割线：原输入框底栏位置现在是空白。
        assert_eq!(buf[(127, 45)].symbol(), " ");
    }

    /// 关键字只在正文里，文件名不含它，也必须列出来。
    #[test]
    fn search_matches_body_not_only_name() {
        let mut st = state(vec![entry("P-某主题.md", 10)]);
        body(&mut st, "P-某主题.md", "正文里出现 zeta关键字 一次");
        st.query = "zeta关键字".into();
        assert_eq!(names(&st), vec!["P-某主题.md".to_string()]);
    }

    /// 查询非空时分类 tab 不再收窄：停在「活跃」也能搜到 R- 与 Archive-。
    #[test]
    fn search_ignores_category_tab() {
        let mut st = state(vec![
            entry("P-项目甲.md", 10),
            entry("A-更早.md", 10 - 172_800),
            entry("R-规则乙.md", 11),
            entry("Archive-旧丙.md", 12),
        ]);
        body(&mut st, "R-规则乙.md", "正文提到 hello");
        body(&mut st, "Archive-旧丙.md", "正文提到 hello");
        body(&mut st, "A-更早.md", "正文提到 hello");
        st.filter = Filter::Active;
        assert!(!names(&st).iter().any(|name| name.starts_with("R-")));
        st.query = "hello".into();
        let found = names(&st);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.iter().any(|name| name.starts_with("A-")));
        assert!(found.iter().any(|name| name.starts_with("R-")));
        assert!(found.iter().any(|name| name.starts_with("Archive-")));
    }

    /// 多词是「任一命中」：加词只变宽，不会把已看到的条目挤掉。
    #[test]
    fn multi_word_is_or() {
        let mut st = state(vec![entry("P-甲.md", 10), entry("P-乙.md", 11)]);
        body(&mut st, "P-甲.md", "alpha");
        body(&mut st, "P-乙.md", "beta");
        st.query = "alpha beta".into();
        assert_eq!(names(&st).len(), 2);
        assert!(search_matches("alpha beta", "P-甲.md", Some("alpha")));
        assert!(search_matches("alpha beta", "x.md", Some("beta")));
        // 文件名也参与匹配，大小写不敏感。
        assert!(search_matches("ALPHA", "P-Alpha主题.md", None));
        assert!(!search_matches("alpha beta", "x.md", Some("gamma")));
        assert!(!search_matches("alpha", "x.md", None));
    }

    /// 走真盘：关键字只写在正文里的笔记，搜索能列出来；读盘路径与线上一致。
    #[test]
    fn search_reads_body_from_disk() {
        let dir = std::env::temp_dir().join(format!("rumi-notes-search-{}", std::process::id()));
        let notes = dir.join("notes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("P-选题簿.md"), "正文在这里提到 quokka 一次\n").unwrap();
        std::fs::write(notes.join("P-别的.md"), "无关内容\n").unwrap();
        let (listed, total) = crate::agent::tools::note::list_notes_with_total(&notes).unwrap();
        let mut st = State::default();
        st.total = total;
        st.entries = listed
            .into_iter()
            .map(|entry| Entry {
                name: entry.name,
                bytes: entry.bytes,
                mtime: entry.mtime,
                priority: entry.priority,
            })
            .collect();
        sort_entries(&mut st.entries);
        // 顺序照抄线上：查询先落，再按查询建索引。
        st.query = "quokka".into();
        st.ensure_bodies_in(&notes);
        assert_eq!(names(&st), vec!["P-选题簿.md".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空查询照旧按分类与二级域词收窄，行为不变。
    #[test]
    fn empty_query_still_respects_filter() {
        let st = state(vec![entry("P-项目甲.md", 10), entry("R-规则乙.md", 11)]);
        assert_eq!(names(&st), vec!["P-项目甲.md".to_string()]);
        assert!(!st.truncated());
        assert_eq!(st.header_rows(), 1);
    }

    /// 头部行数与 draw_list 实际占行一致：分类 / 搜索框 / 截断提示。
    #[test]
    fn header_rows_tracks_search_and_truncation() {
        let mut st = state(vec![entry("P-甲.md", 10)]);
        st.query = "命中".into();
        assert_eq!(st.header_rows(), 2); // 范围提示 + 搜索框
        st.total = 250;
        assert_eq!(st.header_rows(), 3); // 再压一行截断提示
        assert!(st.truncated());
    }

    /// 有真实对话内容（含折行）时，每一行正文到右侧滚动条都留足 3 列。
    #[test]
    fn notes_detail_chat_wrapped_text_keeps_right_gap() {
        use ratatui::backend::TestBackend;
        use super::super::state::{Bubble, Kind};
        use super::super::{Phase, Scope};
        let mut ui = detail_chat_ui(&"笔记正文一行\n".repeat(800));
        for i in 0..30u64 {
            ui.bubbles.push(Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: if i % 2 == 0 { Kind::Human } else { Kind::Llm },
                from: if i % 2 == 0 { "tester".into() } else { "copilot".into() },
                text: format!(
                    "第{i}条消息：这是一段足够长的对话内容，用来触发折行，检查右侧留白。\
                     abcdefghijklmnopqrstuvwxyz0123456789"
                ),
                details: None,
                status: String::new(),
                phase: Phase::Done,
                ts: 1000 + i,
                tag: String::new(),
                task_id: String::new(),
            });
        }
        let mut terminal = ratatui::Terminal::new(TestBackend::new(207, 50)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let buf = terminal.backend().buffer();
        let (ox, oy) = ui.transcript_origin;
        let (w, h) = ui.transcript_size;
        assert!(w > 0 && h > 0);
        let scrollbar_x = 206u16;
        let text_right = ox + w;
        assert_eq!(
            scrollbar_x - text_right,
            paint::NOTES_CHAT_PAD_RIGHT,
            "正文右缘到滚动条应留 3 列"
        );
        for y in oy..oy + h {
            for x in text_right..scrollbar_x {
                assert_eq!(buf[(x, y)].symbol(), " ", "第 {y} 行右留白被正文占用（x={x}）");
            }
        }
    }
}
