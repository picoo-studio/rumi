//! Ruminations 页的笔记段：列表与只读详情。

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use rumi_core::protocol::{Task, TaskExternalLink};

use super::paint;
use super::UiState;

#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub name: String,
    pub bytes: u64,
    pub mtime: i64,
}

#[derive(Default)]
pub(super) struct State {
    pub entries: Vec<Entry>,
    pub selected: Option<String>,
    pub offset: usize,
    pub list: Rect,
    pub list_max: usize,
    /// 测试夹具：为 true 时 refresh 不会覆盖 entries。
    pub frozen: bool,
    content_cache: Option<(String, i64, Result<String, String>)>,
}

impl State {
    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        let name = self.selected.as_deref()?;
        self.entries.iter().find(|entry| same_note(&entry.name, name))
    }

    pub(super) fn set_entries(&mut self, entries: Vec<Entry>) {
        self.frozen = true;
        self.replace_entries(entries);
    }

    fn replace_entries(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        sort_entries(&mut self.entries);
        self.reconcile_selected();
    }

    fn reconcile_selected(&mut self) {
        if self
            .selected
            .as_ref()
            .is_some_and(|name| self.entries.iter().any(|entry| same_note(&entry.name, name)))
        {
            return;
        }
        self.selected = self.entries.first().map(|entry| entry.name.clone());
        self.content_cache = None;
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

/// PARA 列表顺序：Projects → Areas → Resources → Archives。
/// 识别时忽略大小写；无法归入这些前缀的排在最后。
const PARA_PREFIXES: &[&str] = &["P", "A", "R", "Archive"];

/// 文件名在第一个分隔符之前若全是 ASCII 字母，则作为前缀标记。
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

fn para_group(name: &str) -> usize {
    match prefix_badge(stem(name)) {
        Some(badge) => PARA_PREFIXES
            .iter()
            .position(|prefix| prefix.eq_ignore_ascii_case(badge))
            .unwrap_or(PARA_PREFIXES.len()),
        None => PARA_PREFIXES.len(),
    }
}

/// 先按 PARA 分组，组内按修改时间新→旧，再按文件名。
fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        para_group(&a.name)
            .cmp(&para_group(&b.name))
            .then(b.mtime.cmp(&a.mtime))
            .then(stem(&a.name).cmp(stem(&b.name)))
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

pub(super) fn refresh(state: &mut State) {
    if state.frozen {
        return;
    }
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
            })
            .collect(),
        Err(_) => return,
    };
    state.replace_entries(entries);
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
            task.external_links.iter().any(|link| {
                link.kind.eq_ignore_ascii_case("note") && same_note(&link.r#ref, note)
            })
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

fn notes_dir() -> std::path::PathBuf {
    crate::data_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
        .join("notes")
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

pub(super) fn draw_list(
    frame: &mut Frame,
    ui: &mut UiState,
    area: Rect,
    focused: bool,
) {
    ui.tasks.notes.list = Rect::default();
    if area.is_empty() {
        ui.tasks.notes.list_max = 0;
        ui.tasks.notes.offset = 0;
        return;
    }
    let width = area.width.saturating_sub(paint::SCROLLBAR_RESERVE) as usize;
    let entries = ui.tasks.notes.entries.clone();
    if entries.is_empty() {
        ui.tasks.notes.offset = 0;
        ui.tasks.notes.list_max = 0;
        ui.tasks.notes.list = area;
        frame.render_widget(
            Paragraph::new("暂无笔记").style(Style::default().fg(ui.palette.dim)),
            area,
        );
        return;
    }
    let height = area.height as usize;
    let selected = ui.tasks.notes.selected.clone();
    let selected_row = entries
        .iter()
        .position(|entry| selected.as_deref().is_some_and(|name| same_note(&entry.name, name)))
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
    ui.tasks.notes.list = area;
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
        let time = format_list_time(entry.mtime);
        let time_w = unicode_width::UnicodeWidthStr::width(time.as_str());
        let mark_w = unicode_width::UnicodeWidthStr::width(mark);
        let badge_text = badge.map(|b| format!("{b} ")).unwrap_or_default();
        let badge_w = unicode_width::UnicodeWidthStr::width(badge_text.as_str());
        let name_budget = width
            .saturating_sub(mark_w + badge_w + time_w + 1)
            .max(1);
        let name = fit_plain(display, name_budget);
        let used = mark_w
            + badge_w
            + unicode_width::UnicodeWidthStr::width(name.as_str())
            + 1
            + time_w;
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
            y: area.y + i as u16,
            height: 1,
            width: area.width.saturating_sub(paint::SCROLLBAR_RESERVE),
            ..area
        };
        ui.tasks
            .hits
            .push((line_area, super::tasks::Action::JumpNote(entry.name.clone())));
        lines.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: area.width.saturating_sub(paint::SCROLLBAR_RESERVE),
            ..area
        },
    );
    paint::scrollbar(frame, area, entries.len(), offset, &ui.palette);
}

pub(super) fn draw_detail(
    frame: &mut Frame,
    ui: &mut UiState,
    area: Rect,
    records: &[Task],
) {
    if area.is_empty() {
        return;
    }
    let content_area = paint::detail_inner(area);
    let Some(entry) = ui.tasks.notes.selected_entry().cloned() else {
        frame.render_widget(
            Paragraph::new("暂无笔记").style(Style::default().fg(ui.palette.dim)),
            content_area,
        );
        return;
    };
    let width = content_area.width.max(1) as usize;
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
            format!("更新 {} · {}", format_local(entry.mtime), format_bytes(entry.bytes)),
            meta,
        )),
        Line::default(),
    ];
    for line in super::markdown::paint_markdown(
        ui,
        &content,
        Style::default().fg(ui.palette.mist),
        width,
    ) {
        if line.spans.is_empty() {
            lines.push(Line::default());
            continue;
        }
        for row in paint::wrap_spans_hanging(line.spans, width, line.hang) {
            lines.push(Line::from(row));
        }
    }
    let mut related_hits = Vec::new();
    let related = related_tasks(records, &entry.name);
    if !related.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("相关任务".to_string(), head)));
        for task in related {
            let title = task.title.lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or(&task.id);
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
    let height = area.height as usize;
    let detail_pad = super::DETAIL_BOTTOM_PAD.min(height.saturating_sub(1));
    lines.extend((0..detail_pad).map(|_| Line::default()));
    ui.tasks.detail_max = lines.len().saturating_sub(height);
    ui.tasks.detail_scroll = ui.tasks.detail_scroll.min(ui.tasks.detail_max);
    let start = ui.tasks.detail_scroll;
    let visible: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    for (row, task_id) in related_hits {
        if row < start || row >= start + height {
            continue;
        }
        let y = content_area.y + (row - start) as u16;
        ui.tasks.hits.push((
            Rect {
                y,
                height: 1,
                width: content_area.width,
                ..content_area
            },
            super::tasks::Action::JumpTask(task_id),
        ));
    }
    ui.transcript_origin = (content_area.x, content_area.y);
    ui.transcript_size = (content_area.width, content_area.height);
    ui.selectable_lines = visible
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    let visible = visible
        .into_iter()
        .enumerate()
        .map(|(row, line)| super::frame::highlight_selection(ui, row, line))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), content_area);
    paint::scrollbar(
        frame,
        area,
        ui.tasks.detail_max + height,
        ui.tasks.detail_scroll,
        &ui.palette,
    );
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
    fn prefix_badge_reads_letter_head_only() {
        assert_eq!(prefix_badge("P-fictional-note"), Some("P"));
        assert_eq!(prefix_badge("Archive-fictional"), Some("Archive"));
        assert_eq!(prefix_badge("PARA"), None);
        assert_eq!(prefix_badge("12-fictional"), None);
        assert_eq!(prefix_badge("fictional"), None);
    }

    #[test]
    fn notes_sort_in_para_order_then_mtime() {
        let mut entries = vec![
            Entry {
                name: "fictional-loose.md".into(),
                bytes: 1,
                mtime: 30,
            },
            Entry {
                name: "R-fictional-old.md".into(),
                bytes: 1,
                mtime: 10,
            },
            Entry {
                name: "P-fictional-new.md".into(),
                bytes: 1,
                mtime: 20,
            },
            Entry {
                name: "Archive-fictional.md".into(),
                bytes: 1,
                mtime: 40,
            },
            Entry {
                name: "A-fictional.md".into(),
                bytes: 1,
                mtime: 15,
            },
            Entry {
                name: "P-fictional-old.md".into(),
                bytes: 1,
                mtime: 5,
            },
            Entry {
                name: "X-fictional.md".into(),
                bytes: 1,
                mtime: 50,
            },
        ];
        sort_entries(&mut entries);
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "P-fictional-new.md",
                "P-fictional-old.md",
                "A-fictional.md",
                "R-fictional-old.md",
                "Archive-fictional.md",
                "X-fictional.md",
                "fictional-loose.md",
            ]
        );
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
