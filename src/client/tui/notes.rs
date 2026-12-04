//! Ruminations 页的笔记段：列表与只读详情。

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use rumi_core::protocol::{Task, TaskExternalLink};

use super::dictionary::{DictLink, LinkKind};
use super::paint;
use super::tasks::Action;
use super::UiState;

#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub name: String,
    pub bytes: u64,
    pub mtime: i64,
    /// frontmatter 的 `priority:`，缺省 0；只有 R- 规则用它排序。
    pub priority: i64,
}

/// 笔记分类筛选项。默认 `Active` 列 P-/A-/无前缀的活跃笔记，按修改时间倒序混排；
/// 「规则」单列 R- 规则笔记，归档属于休眠区，只有主动切过去才展示。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    Active,
    Resources,
    Archive,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Filter::Active => "活跃",
            Filter::Resources => "规则",
            Filter::Archive => "归档",
        }
    }

    fn matches(self, name: &str) -> bool {
        note_group(name) == self
    }
}

#[derive(Default)]
pub(super) struct State {
    pub entries: Vec<Entry>,
    pub selected: Option<String>,
    pub filter: Filter,
    /// 二级筛选：当前分类下按文件名的域词再收一层，`None` 表示「全部」（默认，不影响任何展示）。
    pub group: Option<String>,
    pub query: String,
    pub searching: bool,
    pub offset: usize,
    pub list: Rect,
    pub list_max: usize,
    /// 测试夹具：为 true 时 refresh 不会覆盖 entries。
    pub frozen: bool,
    /// 上次扫笔记目录的时刻。列表每帧都画，扫一次要 readdir + stat 200 个文件。
    refreshed_at: Option<Instant>,
    content_cache: Option<(String, i64, Result<String, String>)>,
}

impl State {
    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        let name = self.selected.as_deref()?;
        self.entries
            .iter()
            .find(|entry| same_note(&entry.name, name))
    }

    pub(super) fn has_search_bar(&self) -> bool {
        self.searching || !self.query.is_empty()
    }

    /// 当前分类、二级域词与搜索词叠加下的条目，按修改时间倒序。
    pub(super) fn visible(&self) -> impl Iterator<Item = &Entry> {
        let filter = self.filter;
        let group = self.group.as_deref();
        let query = self.query.as_str();
        self.entries.iter().filter(move |entry| {
            filter.matches(&entry.name)
                && group.is_none_or(|group| group_matches(group, &entry.name))
                && query_matches(query, &entry.name)
        })
    }

    /// 二级筛选项：当前分类下出现两次及以上的文件名域词，`None` 打头表示「全部」。
    /// 只出现一次的域词不立标签——它们本来就聚焦，立了反而把行挤满；不足两种时返回空，
    /// 不给只有一种取值的列表占一行。
    pub(super) fn groups(&self) -> Vec<Option<String>> {
        let mut keys: Vec<(String, usize)> = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|entry| self.filter.matches(&entry.name))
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

    /// 可切换的分类标签：始终保留默认「活跃」，其余分类仅在有笔记时显示，避免空类占位。
    pub(super) fn tabs(&self) -> Vec<Filter> {
        let mut tabs = vec![Filter::Active];
        for candidate in [Filter::Resources, Filter::Archive] {
            if self
                .entries
                .iter()
                .any(|entry| note_group(&entry.name) == candidate)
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
        if !query_matches(&self.query, name) {
            self.query.clear();
            self.searching = false;
            changed = true;
        }
        if !self.filter.matches(name) {
            self.filter = note_group(name);
            changed = true;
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

    pub(super) fn set_entries(&mut self, entries: Vec<Entry>) {
        self.frozen = true;
        self.replace_entries(entries);
    }

    fn replace_entries(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        sort_entries(&mut self.entries);
        if !self.tabs().contains(&self.filter) {
            self.filter = Filter::Active;
        }
        self.prune_group();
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

pub(super) fn stem(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

pub(super) fn same_note(left: &str, right: &str) -> bool {
    stem(left) == stem(right)
}

/// 前缀与主题之间的分隔符，如 `P-主题`、`Archive-主题`。
const PREFIX_SEP: char = '-';

/// 文件名开头的类型标记：第一个分隔符之前全是 ASCII 字母，如 `P`、`R`、`Archive`。
pub(super) fn prefix_badge(stem: &str) -> Option<&str> {
    let (head, rest) = stem.split_once(PREFIX_SEP)?;
    if rest.is_empty() {
        return None;
    }
    if !head.is_empty() && head.chars().all(|c| c.is_ascii_alphabetic()) {
        Some(head)
    } else {
        None
    }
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

/// 文件名前缀归到筛选项：R- 是规则笔记，Archive- 是归档；
/// P-/A-/无前缀/不认识的字母头都算活跃。
fn note_group(name: &str) -> Filter {
    match prefix_badge(stem(name)) {
        Some(badge) if badge.eq_ignore_ascii_case("R") => Filter::Resources,
        Some(badge) if badge.eq_ignore_ascii_case("Archive") => Filter::Archive,
        _ => Filter::Active,
    }
}

/// 标题关键字匹配：忽略大小写，空白分词后全部命中即通过。
fn query_matches(query: &str, name: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let hay = stem(name).to_lowercase();
    trimmed
        .split_whitespace()
        .all(|token| hay.contains(&token.to_lowercase()))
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
    let ts = crate::dispatch_log::format_ts(secs.max(0) as u64 * 1000);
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
    if !scan_due(state) {
        return;
    }
    state.refreshed_at = Some(Instant::now());
    let dir = crate::data_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
        .join("notes");
    let entries = match crate::agent::tools::note::list_notes(&dir) {
        Ok(entries) => entries
            .into_iter()
            .map(|entry| Entry {
                name: entry.name,
                bytes: entry.bytes,
                mtime: entry.mtime,
                priority: entry.priority,
            })
            .collect(),
        Err(_) => return,
    };
    state.replace_entries(entries);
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

/// 数据目录：点笔记里的链接要把关系写进任务卡，落盘位置和 CLI 同一条。
pub(super) fn link_dir() -> std::path::PathBuf {
    crate::data_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
}

fn notes_dir() -> std::path::PathBuf {
    link_dir().join("notes")
}

/// 详情里正开着的笔记：点链接时拿它当「从哪篇点进来的」。
pub(super) fn active_note(ui: &UiState) -> Option<String> {
    ui.tasks.notes.selected.clone()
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

fn load_content(state: &mut State, entry: &Entry) -> Result<String, String> {
    if let Some((name, mtime, cached)) = &state.content_cache {
        if same_note(name, &entry.name) && *mtime == entry.mtime {
            return cached.clone();
        }
    }
    let result = crate::agent::tools::note::read_note(&notes_dir(), stem(&entry.name))
        .map(|(_, content)| content);
    state.content_cache = Some((entry.name.clone(), entry.mtime, result.clone()));
    result
}

/// 笔记分类标签行：默认「在办」，Archive 需主动切过去。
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
    // 有笔记时首行给分类标签，可分组的域词不止一个时再占一行，搜索激活或有关键字时再占一行，
    // 列表落在剩下的行里。
    let has_notes = !ui.tasks.notes.entries.is_empty();
    let mut body = if has_notes && area.height > 1 {
        draw_filters(frame, ui, Rect { height: 1, ..area });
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
    let width = body.width.saturating_sub(paint::SCROLLBAR_RESERVE) as usize;
    let entries = ui.tasks.notes.visible_entries();
    if entries.is_empty() {
        ui.tasks.notes.offset = 0;
        ui.tasks.notes.list_max = 0;
        ui.tasks.notes.list = body;
        let empty_text = if !ui.tasks.notes.query.trim().is_empty() {
            "无匹配笔记（Esc 清除）"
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
        let time = if prefix_badge(display).is_some_and(|b| b.eq_ignore_ascii_case("R")) {
            format!("#{}", entry.priority)
        } else {
            format_list_time(entry.mtime)
        };
        let time_w = unicode_width::UnicodeWidthStr::width(time.as_str());
        let mark_w = unicode_width::UnicodeWidthStr::width(mark);
        let badge_text = badge.map(|b| format!("{b} ")).unwrap_or_default();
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
    let content = match load_content(&mut ui.tasks.notes, &entry) {
        Ok(text) => text,
        Err(error) => format!("无法读取笔记：{error}"),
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
                if prefix_badge(stem(&entry.name)).is_some_and(|b| b.eq_ignore_ascii_case("R")) {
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
    let confirmation = task.confirmation.as_ref()?;
    if confirmation.withdrawn || confirmation.answer.is_some() || task.status != "blocked" {
        return None;
    }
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

    #[test]
    fn note_scan_is_throttled_to_one_per_second() {
        let mut state = State::default();
        assert!(scan_due(&state), "首帧要扫");
        state.refreshed_at = Some(Instant::now());
        assert!(!scan_due(&state), "一秒内不再扫");
        state.refreshed_at = Some(Instant::now() - SCAN_INTERVAL - Duration::from_millis(1));
        assert!(scan_due(&state), "过了一秒要重扫");
        state.refreshed_at = None;
        refresh_now(&mut state);
        assert!(state.refreshed_at.is_some(), "强制刷新要真的扫过");
        let frozen = State {
            frozen: true,
            ..State::default()
        };
        assert!(!scan_due(&frozen), "测试夹具不扫目录");
    }

    fn entry(name: &str, mtime: i64) -> Entry {
        Entry {
            name: name.into(),
            bytes: 1,
            mtime,
            priority: 0,
        }
    }

    fn weighted(name: &str, priority: i64) -> Entry {
        Entry {
            name: name.into(),
            bytes: 1,
            mtime: 1,
            priority,
        }
    }

    fn names(state: &State) -> Vec<&str> {
        state.visible().map(|entry| entry.name.as_str()).collect()
    }

    #[test]
    fn default_filter_hides_archive_and_rules_sorts_by_mtime_and_uses_short_chinese_labels() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("Archive-old.md", 40),
            entry("P-plan.md", 20),
            entry("R-rule.md", 10),
            entry("A-area.md", 15),
            entry("loose.md", 30),
        ]);
        assert_eq!(state.filter, Filter::Active);
        // 默认「活跃」不含 R- 规则笔记，也不含归档。
        assert_eq!(names(&state), ["loose.md", "P-plan.md", "A-area.md"]);
        let labels: Vec<_> = state.tabs().iter().map(|filter| filter.label()).collect();
        assert_eq!(labels, ["活跃", "规则", "归档"]);
    }

    #[test]
    fn group_filters_active_notes_by_second_word_and_defaults_to_all() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("P-hub断连兜底.md", 20),
            entry("A-hub重复心跳.md", 15),
            entry("P-cron排队跳过.md", 12),
            entry("P-cron补跑.md", 11),
            entry("P-solo一件事.md", 18),
            entry("R-rule.md", 10),
        ]);
        // 活跃里 hub、cron 各两篇才立标签，只出现一次的 solo 不占标签，「全部」排第一。
        assert_eq!(
            state.groups(),
            vec![None, Some("cron".to_string()), Some("hub".to_string())]
        );
        state.set_group(Some("hub".to_string()));
        assert_eq!(
            names(&state),
            ["P-hub断连兜底.md", "A-hub重复心跳.md"],
            "选具体分组后同分类里别的域词不混进来"
        );
        state.set_group(Some("cron".to_string()));
        assert_eq!(names(&state), ["P-cron排队跳过.md", "P-cron补跑.md"]);
        state.set_group(None);
        assert_eq!(state.visible_len(), 5);
    }

    #[test]
    fn single_prefix_category_hides_group_row() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("P-plan.md", 1),
            entry("P-other.md", 2),
            entry("R-rule.md", 3),
        ]);
        // 活跃只有一处域词能出现两次，不足两种分组：不给只有一种取值的列表白占一行。
        assert!(state.groups().is_empty());
        state.set_filter(Filter::Resources);
        assert!(state.groups().is_empty());
    }

    #[test]
    fn switching_category_prunes_group_that_no_longer_exists() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("P-hub断连兜底.md", 1),
            entry("A-hub重复心跳.md", 2),
            entry("P-cron排队跳过.md", 3),
            entry("P-cron补跑.md", 4),
            entry("R-one.md", 5),
            entry("R-two.md", 6),
        ]);
        state.set_group(Some("hub".to_string()));
        assert_eq!(names(&state), ["A-hub重复心跳.md", "P-hub断连兜底.md"]);
        state.set_filter(Filter::Resources);
        assert_eq!(state.group, None, "新分类里没有 hub 域词就退回全部");
        assert_eq!(names(&state), ["R-one.md", "R-two.md"]);
    }

    #[test]
    fn tabs_hide_empty_categories() {
        let mut state = State::default();
        state.set_entries(vec![entry("P-plan.md", 1), entry("Archive-old.md", 2)]);
        let labels: Vec<_> = state.tabs().iter().map(|filter| filter.label()).collect();
        assert_eq!(labels, ["活跃", "归档"]);
    }

    #[test]
    fn category_matches_prefix_ignoring_case() {
        assert_eq!(note_group("P-plan.md"), Filter::Active);
        assert_eq!(note_group("p-plan.md"), Filter::Active);
        assert_eq!(note_group("R-rule"), Filter::Resources);
        assert_eq!(note_group("r-rule"), Filter::Resources);
        assert_eq!(note_group("A-area"), Filter::Active);
        assert_eq!(note_group("archive-old.md"), Filter::Archive);
        assert_eq!(note_group("Z-other.md"), Filter::Active);
        assert_eq!(note_group("loose.md"), Filter::Active);
        assert_eq!(note_group("P"), Filter::Active);
    }

    #[test]
    fn switching_filter_reconciles_selection_and_reveals_archive() {
        let mut state = State::default();
        state.set_entries(vec![entry("P-plan.md", 20), entry("Archive-old.md", 40)]);
        assert!(same_note(state.selected.as_deref().unwrap(), "P-plan.md"));
        state.set_filter(Filter::Archive);
        assert!(same_note(
            state.selected.as_deref().unwrap(),
            "Archive-old.md"
        ));
        assert_eq!(names(&state), ["Archive-old.md"]);
        // 没有 R- 笔记时「规则」是空分类，不该留着旧选中。
        state.set_filter(Filter::Resources);
        assert!(names(&state).is_empty());
        assert!(state.selected.is_none(), "空分类不该留着旧选中");
        state.set_query("nomatch".into());
        state.reveal("Archive-old.md");
        assert_eq!(state.filter, Filter::Archive);
        assert!(
            state.query.is_empty(),
            "reveal 命中目标时应清除挡路的搜索词"
        );
        assert!(same_note(
            state.selected.as_deref().unwrap(),
            "Archive-old.md"
        ));
    }

    #[test]
    fn query_filters_titles_case_insensitively_with_category() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("P-Notes筛选优化.md", 30),
            entry("R-决策边界.md", 20),
            entry("R-notes-rule.md", 10),
        ]);
        state.set_query("notes".into());
        // 「活跃」只收非 R- 笔记。
        assert_eq!(names(&state), ["P-Notes筛选优化.md"]);
        state.set_filter(Filter::Resources);
        assert_eq!(names(&state), ["R-notes-rule.md"]);
        state.set_query("notes 筛选".into());
        assert!(names(&state).is_empty());
        state.set_filter(Filter::Active);
        assert_eq!(names(&state), ["P-Notes筛选优化.md"]);
        state.clear_search();
        assert_eq!(names(&state), ["P-Notes筛选优化.md"]);
        state.set_filter(Filter::Resources);
        assert_eq!(names(&state), ["R-notes-rule.md", "R-决策边界.md"]);
    }

    #[test]
    fn prefix_badge_reads_letter_head_only() {
        assert_eq!(prefix_badge("P-fictional-note"), Some("P"));
        assert_eq!(prefix_badge("Archive-fictional"), Some("Archive"));
        assert_eq!(prefix_badge("PARA"), None);
        assert_eq!(prefix_badge("12-fictional"), None);
        assert_eq!(prefix_badge("fictional"), None);
    }

    #[test]
    fn group_key_skips_type_marker_and_takes_second_word() {
        // 类型标记（第一个词）不算分组。
        assert_eq!(group_key("P-cron排队跳过"), Some("cron"));
        assert_eq!(group_key("R-AIDE"), Some("AIDE"));
        assert_eq!(group_key("P-max-qa-agent集成"), Some("max"));
        assert_eq!(group_key("P-hub断连兜底"), Some("hub"));
        // 中文主题整段算一个词，不被切成碎块。
        assert_eq!(group_key("P-笔记写入守卫"), Some("笔记写入守卫"));
        assert_eq!(
            group_key("Archive-自助餐-取舍表原件-01营业准备"),
            Some("自助餐")
        );
        // 没有类型标记时第一个词就是分组。
        assert_eq!(group_key("笔记-hub"), Some("笔记"));
        assert_eq!(group_key("loose"), Some("loose"));
        assert_eq!(group_key("-"), None);
    }

    #[test]
    fn group_matches_ignores_case_and_needs_same_word() {
        assert!(group_matches("hub", "P-hub断连兜底.md"));
        assert!(group_matches("HUB", "P-HUB兜底.md"));
        assert!(!group_matches("hub", "P-hubxy兜底.md"));
        assert!(!group_matches("P", "P-hub兜底.md"), "类型标记不当分组");
        assert!(!group_matches("hub", "loose.md"));
    }

    #[test]
    fn notes_sort_rules_by_weight_then_others_by_mtime() {
        let mut entries = vec![
            entry("fictional-loose.md", 30),
            entry("R-fictional-old.md", 10),
            entry("P-fictional-new.md", 20),
            entry("Archive-fictional.md", 40),
            entry("A-fictional.md", 15),
            entry("P-fictional-old.md", 5),
            entry("X-fictional.md", 50),
        ];
        sort_entries(&mut entries);
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                // 规则在前，权重同为 0 时按名字；其余按修改时间新→旧。
                "R-fictional-old.md",
                "X-fictional.md",
                "Archive-fictional.md",
                "fictional-loose.md",
                "P-fictional-new.md",
                "A-fictional.md",
                "P-fictional-old.md",
            ]
        );
    }

    #[test]
    fn rule_weight_beats_mtime_and_name() {
        let mut state = State::default();
        state.set_entries(vec![
            entry("P-fresh.md", 99),
            weighted("R-a-low.md", 10),
            weighted("R-z-high.md", 50),
            weighted("R-m-mid.md", 30),
            weighted("R-no-weight.md", 0),
        ]);
        state.set_filter(Filter::Resources);
        assert_eq!(
            names(&state),
            ["R-z-high.md", "R-m-mid.md", "R-a-low.md", "R-no-weight.md"]
        );
        // 非规则视图不受权重影响，仍是时间序。
        state.set_filter(Filter::Active);
        assert_eq!(names(&state), ["P-fresh.md"]);
    }

    #[test]
    fn same_note_ignores_md_suffix() {
        assert!(same_note("fictional-note.md", "fictional-note"));
        assert!(same_note("fictional-note", "fictional-note.md"));
        assert!(!same_note("fictional-note", "other-note"));
    }

    fn fictional_task(id: &str, kind: &str, reference: &str) -> Task {
        let mut task = Task {
            id: id.into(),
            job_id: id.into(),
            jobs: Vec::new(),
            scope: rumi_core::protocol::Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: format!("goal-{id}"),
            status: "queued".into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: String::new(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        };
        task.external_links.push(TaskExternalLink {
            kind: kind.into(),
            r#ref: reference.into(),
            open: String::new(),
            label: String::new(),
        });
        task
    }

    #[test]
    fn related_tasks_match_note_kind() {
        let records = vec![
            fictional_task("fictional-task", "note", "fictional-note"),
            fictional_task("other-task", "pr", "fictional-note"),
        ];
        let found = related_tasks(&records, "fictional-note.md");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "fictional-task");
    }
}

#[cfg(test)]
mod link_cells_tests {
    use super::*;
    use ratatui::style::Style;
    use ratatui::text::Span;

    fn row(parts: Vec<(&str, Option<&str>)>) -> paint::LinkedRow<DictLink> {
        let mut spans = Vec::new();
        let mut links = Vec::new();
        for (text, target) in parts {
            spans.push(Span::styled(text.to_string(), Style::default()));
            links.push(target.map(|name| DictLink {
                kind: super::super::dictionary::LinkKind::Note,
                target: name.to_string(),
            }));
        }
        paint::LinkedRow { spans, links }
    }

    #[test]
    fn link_cells_report_column_and_width_of_each_link() {
        let cells = link_cells(&row(vec![
            ("前 ", None),
            ("P-一", Some("P-一")),
            (" 后", None),
        ]));
        assert_eq!(cells.len(), 1);
        let (col, width, link) = &cells[0];
        assert_eq!(*col, 3, "列号要算上前面的普通文字（中文占 2 列）");
        assert_eq!(*width, 4, "宽度按显示宽度算，点击区域才贴合文字");
        assert_eq!(link.target, "P-一");
    }

    #[test]
    fn link_cells_skip_empty_text_and_keep_multiple_links() {
        let cells = link_cells(&row(vec![
            ("", Some("空")),
            ("A", Some("A")),
            ("B", Some("B")),
        ]));
        assert_eq!(cells.len(), 2, "空文字不占点击区域");
        assert_eq!(cells[0].0, 0);
        assert_eq!(cells[1].0, 1);
        assert_eq!(cells[1].2.target, "B");
    }
}

#[cfg(test)]
mod note_detail_link_tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn hit_targets(ui: &UiState) -> Vec<String> {
        ui.tasks
            .hits
            .iter()
            .filter_map(|(_, action)| match action {
                super::super::tasks::Action::DictLink(link) => Some(link.target.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn note_detail_turns_bracket_links_into_click_targets() {
        let mut ui = crate::client::tui::tests::sample();
        let mtime = 7;
        ui.tasks.notes.set_entries(vec![Entry {
            name: "P-target.md".into(),
            bytes: 32,
            mtime,
            priority: 0,
        }]);
        ui.tasks.notes.selected = Some("P-target.md".into());
        // 命中缓存，避免真去读笔记目录。
        ui.tasks.notes.content_cache = Some((
            "P-target.md".into(),
            mtime,
            Ok("见 [[P-target]] 与 [[P-other]]\n".into()),
        ));
        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal
            .draw(|frame| draw_detail(frame, &mut ui, Rect::new(0, 0, 60, 14), &[]))
            .unwrap();
        assert_eq!(
            hit_targets(&ui),
            ["P-target", "P-other"],
            "双链要变成可点条目，点了才知道去哪"
        );
    }

    #[test]
    fn note_detail_keeps_dictionary_links_clickable() {
        let mut ui = crate::client::tui::tests::sample();
        ui.dictionary = super::super::dictionary::Dictionary::parse(
            "| 词条 | 定义 | 来源 | 登记日 | link |\n             |---|---|---|---|---|\n             | 【P-会话lane隔离】 | 分家 | 笔记 | 2026-12-02 | link: task:t-lane |\n",
        );
        let mtime = 9;
        ui.tasks.notes.set_entries(vec![Entry {
            name: "P-index.md".into(),
            bytes: 20,
            mtime,
            priority: 0,
        }]);
        ui.tasks.notes.selected = Some("P-index.md".into());
        ui.tasks.notes.content_cache = Some((
            "P-index.md".into(),
            mtime,
            Ok("背景见【P-会话lane隔离】。\n".into()),
        ));
        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal
            .draw(|frame| draw_detail(frame, &mut ui, Rect::new(0, 0, 60, 14), &[]))
            .unwrap();
        assert_eq!(
            hit_targets(&ui),
            ["t-lane"],
            "词条 link 列写的任务要能被点开"
        );
    }
}

#[cfg(test)]
mod note_avg_tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn fictional_task(id: &str) -> Task {
        Task {
            id: id.into(),
            job_id: id.into(),
            jobs: Vec::new(),
            scope: rumi_core::protocol::Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: id.into(),
            status: "queued".into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: String::new(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        }
    }

    fn blocked_task(id: &str, from: &str) -> Task {
        let mut task = fictional_task(id);
        task.status = "blocked".into();
        task.from = from.into();
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: rumi_core::protocol::TaskQuestion {
                id: "q-1".into(),
                version: "v2".into(),
                title: "选哪个".into(),
                prompt: "挑一个".into(),
                options: vec![
                    rumi_core::protocol::TaskOption {
                        id: "small".into(),
                        label: "小改".into(),
                        cost: "5 分钟".into(),
                        explanation: None,
                    },
                    rumi_core::protocol::TaskOption {
                        id: "big".into(),
                        label: "大改".into(),
                        cost: String::new(),
                        explanation: None,
                    },
                ],
                default_option: Some("small".into()),
                explanations: Vec::new(),
                allow_input: false,
            },
            answer: None,
        });
        task
    }

    fn draw(ui: &mut UiState, content: &str, records: &[Task]) {
        let mtime = 5;
        ui.tasks.notes.set_entries(vec![Entry {
            name: "P-target.md".into(),
            bytes: 16,
            mtime,
            priority: 0,
        }]);
        ui.tasks.notes.selected = Some("P-target.md".into());
        // 命中缓存，避免真去读笔记目录。
        ui.tasks.notes.content_cache = Some(("P-target.md".into(), mtime, Ok(content.into())));
        let mut terminal = Terminal::new(TestBackend::new(70, 18)).unwrap();
        terminal
            .draw(|frame| draw_detail(frame, ui, Rect::new(0, 0, 70, 18), records))
            .unwrap();
    }

    fn answer_options(ui: &UiState) -> Vec<String> {
        ui.tasks
            .hits
            .iter()
            .filter_map(|(_, action)| match action {
                super::super::tasks::Action::NoteAnswer(target) => target.option_id.clone(),
                _ => None,
            })
            .collect()
    }

    fn linked_row(parts: Vec<(&str, Option<&str>)>) -> paint::LinkedRow<DictLink> {
        let mut spans = Vec::new();
        let mut links = Vec::new();
        for (text, target) in parts {
            spans.push(Span::styled(text.to_string(), Style::default()));
            links.push(target.map(|name| DictLink {
                kind: LinkKind::Note,
                target: name.to_string(),
            }));
        }
        paint::LinkedRow { spans, links }
    }

    #[test]
    fn pending_question_under_task_link_offers_clickable_options() {
        let mut ui = crate::client::tui::tests::sample();
        ui.name = "alice".into();
        draw(
            &mut ui,
            "见 [[t-blocked]]\n",
            &[blocked_task("t-blocked", "alice")],
        );
        assert_eq!(
            answer_options(&ui),
            ["small", "big"],
            "待决任务的选项要直接摆在正文里，点了就能答"
        );
    }

    #[test]
    fn options_hidden_when_question_already_settled() {
        let mut ui = crate::client::tui::tests::sample();
        ui.name = "alice".into();
        let mut task = blocked_task("t-blocked", "alice");
        task.status = "running".into();
        draw(&mut ui, "见 [[t-blocked]]\n", &[task]);
        assert!(answer_options(&ui).is_empty(), "不是待决状态就不该摆选项");
    }

    #[test]
    fn options_hidden_for_other_requester() {
        let mut ui = crate::client::tui::tests::sample();
        ui.name = "alice".into();
        draw(
            &mut ui,
            "见 [[t-blocked]]\n",
            &[blocked_task("t-blocked", "bob")],
        );
        assert!(
            answer_options(&ui).is_empty(),
            "只有原任务提出人能答，别人不给选项"
        );
    }

    #[test]
    fn links_already_registered_on_task_turn_gold() {
        let ui = crate::client::tui::tests::sample();
        let mut task = fictional_task("t-linked");
        task.external_links.push(TaskExternalLink {
            kind: "note".into(),
            r#ref: "P-target".into(),
            open: String::new(),
            label: String::new(),
        });
        let records = vec![task];
        let linked = linked_task_ids(&records, "P-target.md");
        let mut row = linked_row(vec![
            ("某任务", Some("t-linked")),
            ("某笔记", Some("P-other")),
        ]);
        recolor_links(&ui, &records, &linked, &mut row);
        assert_eq!(
            row.spans[0].style.fg,
            Some(ui.palette.gold),
            "已登记到任务卡的链接要变色"
        );
        assert_eq!(row.spans[1].style.fg, None, "没登记的链接保持原色");
    }

    #[test]
    fn attach_note_link_keeps_one_link_per_note() {
        let mut records = vec![fictional_task("t-1")];
        attach_note_link(&mut records, "t-1", "P-target");
        attach_note_link(&mut records, "t-1", "P-target.md");
        assert_eq!(records[0].external_links.len(), 1, "同一篇笔记只登记一次");
        assert!(has_note_link(&records[0], "P-target.md"));
        assert_eq!(
            related_tasks(&records, "P-target.md").len(),
            1,
            "任务卡的「相关任务」立刻可见"
        );
    }

    #[test]
    fn link_note_to_task_writes_task_record() {
        let stamp = format!("{}-{}", std::process::id(), rumi_core::protocol::nid());
        let data = std::env::temp_dir().join(format!("rumi-note-link-{stamp}"));
        std::fs::create_dir_all(&data).unwrap();
        let record = crate::dispatch_log::task::TaskRecord {
            id: "fictional-task".into(),
            ..Default::default()
        };
        crate::dispatch_log::task::save(&data, &record).unwrap();
        link_note_to_task(&data, "fictional-task", "P-target").unwrap();
        let saved = crate::dispatch_log::task::load(&data, "fictional-task").unwrap();
        assert!(
            saved
                .external_links
                .iter()
                .any(|link| link.kind == "note" && link.r#ref == "P-target"),
            "点完链接任务卡上要留下 kind=note 记录"
        );
        let _ = std::fs::remove_dir_all(&data);
    }
}
