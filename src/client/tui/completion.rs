//! completion responsibility extracted from the event loop.

use super::commands::{Command, COMMANDS};
use super::*;

pub(super) fn complete_input(ui: &mut UiState) {
    sync_comp(ui);
    if let Some(hit) = selected(ui) {
        apply_hit(ui, &hit);
    } else if ui.name.is_empty() && ui.input.is_empty() && valid_name(&ui.host_name) {
        ui.input = format!("/{}", ui.host_name);
        ui.cursor = ui.input.chars().count();
    }
}

pub(super) struct Hit {
    pub(super) show: String,
    pub(super) hint: String,
    pub(super) replace: String,
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) enum Slot {
    Cmd {
        typed: String,
        start: usize,
        end: usize,
    },
    At {
        typed: String,
        start: usize,
        end: usize,
        bare: bool,
    },
    Name {
        typed: String,
        start: usize,
        end: usize,
    },
    Hash {
        typed: String,
        start: usize,
        end: usize,
    },
}

pub(super) fn hits(ui: &UiState) -> Vec<Hit> {
    let Some(slot) = slot(&ui.input, ui.cursor) else {
        return Vec::new();
    };
    let found = hits_for(ui, &slot);
    if already_complete(&slot, &found) {
        return Vec::new();
    }
    found
}

pub(super) fn hits_for(ui: &UiState, slot: &Slot) -> Vec<Hit> {
    match slot {
        Slot::Cmd { typed, start, end } => cmd_hits(ui, typed, *start, *end),
        Slot::At {
            typed,
            start,
            end,
            bare,
        } => {
            if *bare {
                peer_hits(ui, typed, *start, *end, false)
            } else {
                agent_hits(ui, typed, *start, *end)
            }
        }
        Slot::Name { typed, start, end } => name_arg_hits(ui, typed, *start, *end),
        Slot::Hash { typed, start, end } => hash_hits(ui, typed, *start, *end),
    }
}

/// `#` 两路候选合一：词条库（R- 且 `entry: true`，正文也认它做高亮）与
/// R-／P-／A- 全部笔记篇。同一条篇经两路命中时只留词条那路，形态仍是 `#词条名`。
pub(super) fn hash_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut seen: Vec<String> = Vec::new();
    let mut found: Vec<dictionary::Completion<'_>> = Vec::new();
    for item in ui.dictionary.entry_completions(typed) {
        // 词条篇在笔记那路也叫 `R-<词条>`，一并占位，免得同篇出两条。
        seen.push(item.name.to_lowercase());
        seen.push(format!("{}{}", dictionary::ENTRY_PREFIX, item.name).to_lowercase());
        found.push(item);
    }
    for item in ui
        .dictionary
        .note_completions(typed, dictionary::HASH_PREFIXES)
    {
        let key = item.name.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        found.push(item);
    }
    found.sort_by(by_recency);
    found
        .into_iter()
        .map(|item| Hit {
            show: format!("#{}", item.name),
            hint: item.hint.to_string(),
            replace: format!("#{} ", item.name),
            start,
            end,
        })
        .collect()
}

/// 近改的在前；同 mtime 按篇名升序；查不到 mtime（`R-dictionary.md` 表行）排最后。
fn by_recency(
    a: &dictionary::Completion<'_>,
    b: &dictionary::Completion<'_>,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.mtime, b.mtime) {
        (Some(x), Some(y)) => y.cmp(&x).then_with(|| a.name.cmp(b.name)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.name.cmp(b.name),
    }
}

pub(super) fn cmd_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = Vec::new();
    if ui.name.is_empty() {
        if let Some(hit) = host_hit(ui, typed, start, end, true) {
            hits.push(hit);
        }
    }
    let mut cmds: Vec<_> = COMMANDS
        .iter()
        .flat_map(|(_, names, hint, takes)| {
            let count = if typed.is_empty() { 1 } else { names.len() };
            names
                .iter()
                .take(count)
                .map(move |name| (*name, *hint, *takes))
        })
        .filter(|(c, _, _)| c.starts_with(typed))
        .collect();
    if ui.name.is_empty() {
        cmds.sort_by_key(|(c, _, _)| (*c != "name", *c));
    }
    hits.extend(cmds.into_iter().map(|(c, hint, takes)| Hit {
        show: format!("/{c}"),
        hint: hint.to_string(),
        replace: if takes {
            format!("/{c} ")
        } else {
            format!("/{c}")
        },
        start,
        end,
    }));
    hits
}

pub(super) fn name_arg_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = peer_hits(ui, typed, start, end, false);
    if naming_arg(&ui.input) {
        if let Some(hit) = host_hit(ui, typed, start, end, false) {
            if !hits.iter().any(|h| h.show == hit.show) {
                hits.insert(0, hit);
            }
        }
    }
    hits
}

pub(super) fn host_hit(
    ui: &UiState,
    typed: &str,
    start: usize,
    end: usize,
    slash: bool,
) -> Option<Hit> {
    if !valid_name(&ui.host_name) || !ui.host_name.starts_with(typed) {
        return None;
    }
    let name = ui.host_name.as_str();
    Some(Hit {
        show: if slash {
            format!("/{name}")
        } else {
            name.to_string()
        },
        hint: "本机".into(),
        replace: if slash {
            format!("/{name}")
        } else {
            format!("{name} ")
        },
        start,
        end,
    })
}

pub(super) fn naming_arg(input: &str) -> bool {
    let cmd = input.split_whitespace().next().unwrap_or("");
    matches!(cmd, "/名称" | "/name")
}

pub(super) fn agent_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    super::mentions::executor_names(ui)
        .into_iter()
        .filter(|name| name.starts_with(typed))
        .map(|name| Hit {
            show: format!("@{name}"),
            hint: if name == RUMI {
                "会话助手"
            } else {
                "执行器"
            }
            .into(),
            replace: format!("@{name} "),
            start,
            end,
        })
        .collect()
}

pub(super) fn peer_hits(
    ui: &UiState,
    typed: &str,
    start: usize,
    end: usize,
    with_at: bool,
) -> Vec<Hit> {
    let mut names: Vec<&str> = ui
        .peers
        .iter()
        .map(|s| s.as_str())
        .filter(|p| p.starts_with(typed) && !(with_at && *p == ui.name))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| Hit {
            show: if with_at {
                format!("@{name}")
            } else {
                name.to_string()
            },
            hint: if with_at && ui.devices.is_empty() {
                String::new()
            } else {
                presence_hint(ui, name)
            },
            replace: if with_at {
                format!("@{name} ")
            } else {
                format!("{name} ")
            },
            start,
            end,
        })
        .collect()
}

pub(super) fn already_complete(slot: &Slot, found: &[Hit]) -> bool {
    if found.len() != 1 {
        return false;
    }
    match slot {
        Slot::Cmd { typed, .. } => found[0].show == format!("/{typed}"),
        Slot::At { typed, .. } => {
            rumi_core::protocol::is_rumi(typed) || found[0].show.trim_start_matches('@') == typed
        }
        Slot::Name { typed, .. } => found[0].show == *typed,
        Slot::Hash { typed, .. } => {
            found[0]
                .show
                .strip_prefix('#')
                .unwrap_or(found[0].show.as_str())
                == typed
        }
    }
}

pub(super) fn pending_completion(ui: &UiState) -> Option<Hit> {
    let slot = slot(&ui.input, ui.cursor)?;
    let found = hits_for(ui, &slot);
    if found.is_empty() || already_complete(&slot, &found) {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    found.into_iter().nth(i)
}

pub(super) fn selected(ui: &UiState) -> Option<Hit> {
    let found = hits(ui);
    if found.is_empty() {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    Some(found.into_iter().nth(i).unwrap())
}

pub(super) fn apply_hit(ui: &mut UiState, hit: &Hit) {
    let start = byte_at(&ui.input, hit.start);
    let end = byte_at(&ui.input, hit.end);
    ui.input.replace_range(start..end, &hit.replace);
    ui.cursor = hit.start + hit.replace.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
}

pub(super) fn sync_comp(ui: &mut UiState) {
    let key = match slot(&ui.input, ui.cursor) {
        Some(Slot::Cmd { typed, .. }) => format!("/{typed}"),
        Some(Slot::At { typed, bare, .. }) => format!("@{typed}:{bare}"),
        Some(Slot::Name { typed, .. }) => format!("n:{typed}"),
        Some(Slot::Hash { typed, .. }) => format!("#{typed}"),
        None => String::new(),
    };
    if ui.comp_key != key {
        ui.comp_key = key;
        ui.comp_i = 0;
    }
    let n = hits(ui).len();
    if n == 0 {
        ui.comp_i = 0;
    } else if ui.comp_i >= n {
        ui.comp_i = n - 1;
    }
}

pub(super) fn slot(input: &str, cursor: usize) -> Option<Slot> {
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let (start, end) = word_bounds(&chars, cursor);
    if start == end {
        return gap_name_slot(&chars, cursor);
    }
    let word: String = chars[start..end].iter().collect();
    if start == 0 {
        if let Some(typed) = word.strip_prefix('/') {
            return Some(Slot::Cmd {
                typed: typed.to_string(),
                start,
                end,
            });
        }
    }
    let bare = name_cmd_before(&chars, start);
    if let Some(typed) = word.strip_prefix('@') {
        return Some(Slot::At {
            typed: typed.to_string(),
            start,
            end,
            bare,
        });
    }
    // '@' 紧贴中文等非名字字符也要唤起清单：取词内光标前最后一个 '@'，
    // 边界与发送侧 locate_mention 一致（ASCII 名字字符紧贴不触发，避开邮箱）。
    if let Some(at) = (start..cursor).rev().find(|&i| chars[i] == '@') {
        if at == start || !crate::client::mention::name_cont(chars[at - 1]) {
            return Some(Slot::At {
                typed: chars[at + 1..end].iter().collect(),
                start: at,
                end,
                bare,
            });
        }
    }
    if let Some(typed) = word.strip_prefix('#') {
        return Some(Slot::Hash {
            typed: typed.to_string(),
            start,
            end,
        });
    }
    if bare {
        return Some(Slot::Name {
            typed: word,
            start,
            end,
        });
    }
    None
}

pub(super) fn word_bounds(chars: &[char], cursor: usize) -> (usize, usize) {
    let mut start = cursor;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = cursor;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    (start, end)
}

pub(super) fn gap_name_slot(chars: &[char], cursor: usize) -> Option<Slot> {
    if cursor == 0 || !chars.get(cursor - 1).is_some_and(|c| c.is_whitespace()) {
        return None;
    }
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return None;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() {
        return None;
    }
    Some(Slot::Name {
        typed: String::new(),
        start: cursor,
        end: cursor,
    })
}

pub(super) fn name_cmd_before(chars: &[char], word_start: usize) -> bool {
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    if i > word_start {
        return false;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return false;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i == word_start
}

pub(super) fn is_name_cmd(word: &str) -> bool {
    word.strip_prefix('/').and_then(Command::parse) == Some(Command::Name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    const BASE_SECS: u64 = 1_700_000_000;

    fn temp_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-comp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("notes")).expect("temp notes");
        dir
    }

    /// 写一篇笔记；`secs` 为 `None` 时不动 mtime。
    fn note(notes: &Path, name: &str, content: &str, secs: Option<u64>) {
        let path = notes.join(format!("{name}.md"));
        std::fs::write(&path, content).expect("write note");
        if let Some(secs) = secs {
            let file = std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open note");
            file.set_modified(UNIX_EPOCH + Duration::from_secs(BASE_SECS + secs))
                .expect("set mtime");
        }
    }

    fn ui_with(data: &Path) -> UiState {
        let mut ui = super::state::bare("tester");
        ui.dictionary.refresh_from_data_dir(Some(data), true);
        ui
    }

    fn shows(hits: &[Hit]) -> Vec<String> {
        hits.iter().map(|hit| hit.show.clone()).collect()
    }

    #[test]
    fn room_mention_completion_keeps_people_devices_and_aliases_out() {
        let mut ui = super::state::bare("tester");
        ui.input = "@".into();
        ui.cursor = 1;
        ui.agents = ["rumi", "llm", "reviewer", "reviewer"]
            .map(str::to_owned)
            .to_vec();
        ui.peers = vec!["smc".into()];
        ui.backends.push(rumi_core::protocol::Backend {
            name: "smc".into(),
            owner: "smc".into(),
            state: rumi_core::protocol::Backend::READY.into(),
        });
        assert_eq!(shows(&hits(&ui)), ["@rumi", "@reviewer"]);
    }

    #[test]
    fn at_after_cjk_opens_mention_list_and_replaces_only_the_at_word() {
        let mut ui = super::state::bare("tester");
        ui.agents = vec!["smc".into()];
        ui.input = "中文@".into();
        ui.cursor = 3;
        assert_eq!(shows(&hits(&ui)), ["@rumi", "@smc"]);
        ui.input = "中文@s".into();
        ui.cursor = 4;
        assert_eq!(shows(&hits(&ui)), ["@smc"]);
        let hit = selected(&ui).expect("候选");
        apply_hit(&mut ui, &hit);
        assert_eq!(ui.input, "中文@smc ");
        assert_eq!(ui.cursor, 7);
        // 发送侧同一条边界：中文紧贴的 @ 也能路由。
        let names = executor_names(&ui);
        let found = locate_mention(&ui.input, &names).expect("mention");
        assert_eq!(found.token, "smc");
        assert_eq!(mention_body(&ui.input, found.start, found.end), "中文");
    }

    #[test]
    fn at_inside_ascii_word_or_before_cursor_does_not_open_list() {
        let mut ui = super::state::bare("tester");
        ui.agents = vec!["smc".into()];
        // 邮箱形态：ASCII 名字字符紧贴 '@' 不触发。
        ui.input = "bob@".into();
        ui.cursor = 4;
        assert!(hits(&ui).is_empty());
        // 光标还在 '@' 前面：不触发。
        ui.input = "中文@sm".into();
        ui.cursor = 2;
        assert!(hits(&ui).is_empty());
        // 光标在 '@' 后一个字：照常触发。
        ui.cursor = 3;
        assert_eq!(shows(&hits(&ui)), ["@smc"]);
    }

    #[test]
    fn mull_is_not_a_slash_command() {
        let mut ui = super::state::bare("tester");
        for prefix in ["/mull", "/rum"] {
            ui.input = prefix.into();
            ui.cursor = prefix.len();
            assert!(hits(&ui).is_empty());
        }
    }

    #[test]
    fn slash_menu_shows_active_commands_and_omits_retired_commands() {
        let mut ui = super::state::bare("tester");
        ui.input = "/".into();
        ui.cursor = 1;
        let list = shows(&hits(&ui));
        for command in ["/reconnect", "/paste"] {
            assert!(list.iter().any(|entry| entry == command), "{command}");
        }
        assert!(!list.iter().any(|entry| entry == "/executor"));
        for command in ["tasks", "cron", "task", "help", "chat"] {
            assert!(super::commands::Command::parse(command).is_none());
            assert!(!list.iter().any(|entry| entry == &format!("/{command}")));
        }
        ui.comp_i = list.iter().position(|entry| entry == "/reconnect").unwrap();
        let visible = super::suggest::lines(&ui, 80);
        assert!(visible
            .iter()
            .any(|line| line.to_string().contains("/reconnect")));
        assert!(visible.last().unwrap().to_string().contains("↑↓ 浏览"));
    }

    #[test]
    fn retired_help_and_chat_are_unknown_commands() {
        let mut ui = super::state::bare("tester");
        for (text, command) in [("/help", "/help"), ("/chat hello", "/chat")] {
            assert!(!super::commands::handle_cmd(&mut ui, text, None, &mut None));
            assert_eq!(ui.toast, format!("未知命令 {command}"));
            assert!(ui.input.is_empty());
        }
    }

    /// `#P-` 收窄到 P- 篇，hint 是 summary 第一分句，插入仍是 `#篇名 `。
    #[test]
    fn hash_p_prefix_yields_p_notes_with_summary_hint() {
        let data = temp_data("p-prefix");
        note(
            &data.join("notes"),
            "P-决策板",
            "---\nsummary: 唯一决策入口：待拍板 3 项；合并冻结到 S7 完成\ndate: 2026-12-04\n---\n\n# 决策板\n\n正文首句不该被选。\n",
            Some(10),
        );
        let ui = ui_with(&data);
        let hits = hash_hits(&ui, "P-", 0, 2);
        assert_eq!(shows(&hits), vec!["#P-决策板"]);
        assert_eq!(hits[0].hint, "唯一决策入口：待拍板 3 项");
        assert_eq!(hits[0].replace, "#P-决策板 ");
        assert_eq!((hits[0].start, hits[0].end), (0, 2));
        assert_eq!(
            shows(&hash_hits(&ui, "p-", 0, 2)),
            vec!["#P-决策板"],
            "前缀过滤忽略大小写"
        );
    }

    #[test]
    fn hash_list_wraps_hint_at_peer_width() {
        let data = temp_data("wrap-peer-width");
        let notes = data.join("notes");
        note(
            &notes,
            "P-长摘要",
            "一段在窄窗口肯定放不下的中文摘要",
            Some(10),
        );
        note(&notes, "P-短摘要", "短摘要", Some(0));
        let mut ui = ui_with(&data);
        ui.input = "#P-".into();
        ui.cursor = 3;

        let narrow = super::suggest::lines(&ui, 24);
        let peer_cap = 24 * 8 / 10;
        assert!(narrow.len() > 2, "窄窗口的 hint 应折成多行：{narrow:?}");
        assert!(
            narrow.iter().all(|line| line.width() <= peer_cap),
            "每行宽度不超过对方气泡宽度 {peer_cap}：{:?}",
            narrow.iter().map(|line| line.width()).collect::<Vec<_>>()
        );
        let joined: String = narrow
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("")
            .replace(' ', "");
        assert!(joined.contains("#P-长摘要"));
        assert!(joined.contains("一段在窄窗口肯定放不下的中文摘要"));
        assert!(joined.contains("#P-短摘要"));
        assert!(!joined.contains('…'), "多行折行不应再单行截断：{narrow:?}");

        let wide = super::suggest::lines(&ui, 80);
        assert_eq!(wide.len(), 2);
        assert!(wide[0]
            .to_string()
            .contains("一段在窄窗口肯定放不下的中文摘要"));
        std::fs::remove_dir_all(&data).expect("remove temp notes");
    }

    /// 全量列表按 mtime 从新到旧。
    #[test]
    fn hash_list_is_newest_first() {
        let data = temp_data("order");
        let notes = data.join("notes");
        note(
            &notes,
            "P-旧",
            "---\nsummary: 旧的一篇\n---\n\n正文\n",
            Some(0),
        );
        note(
            &notes,
            "P-中",
            "---\nsummary: 中间一篇\n---\n\n正文\n",
            Some(10),
        );
        note(
            &notes,
            "P-新",
            "---\nsummary: 新的一篇\n---\n\n正文\n",
            Some(20),
        );
        let ui = ui_with(&data);
        assert_eq!(
            shows(&hash_hits(&ui, "", 0, 1)),
            vec!["#P-新", "#P-中", "#P-旧"]
        );
    }

    /// 同 mtime 按篇名升序。
    #[test]
    fn hash_same_mtime_is_ordered_by_name() {
        let data = temp_data("same-mtime");
        let notes = data.join("notes");
        note(&notes, "P-b", "---\nsummary: b\n---\n\n正文\n", Some(5));
        note(&notes, "P-a", "---\nsummary: a\n---\n\n正文\n", Some(5));
        let ui = ui_with(&data);
        assert_eq!(shows(&hash_hits(&ui, "", 0, 1)), vec!["#P-a", "#P-b"]);
    }

    /// 查不到 mtime 的表行排在有 mtime 的篇之后。
    #[test]
    fn hash_table_rows_without_mtime_come_last() {
        let data = temp_data("no-mtime");
        let notes = data.join("notes");
        note(
            &notes,
            "P-新",
            "---\nsummary: 新的一篇\n---\n\n正文\n",
            Some(20),
        );
        note(
            &notes,
            "R-dictionary",
            "| 词条 | 定义 | 来源 | 登记日 |\n| --- | --- | --- | --- |\n| 表行词 | 表里的定义 | 手册 | 2026-12-01 |\n",
            Some(0),
        );
        let ui = ui_with(&data);
        assert_eq!(
            shows(&hash_hits(&ui, "", 0, 1)),
            vec!["#P-新", "#R-dictionary", "#表行词"]
        );
    }

    /// `#A-` 零篇时为空且不 panic（空库、有库两种情况都试）。
    #[test]
    fn hash_a_prefix_is_empty_without_a_notes() {
        let empty = super::state::bare("tester");
        assert!(hash_hits(&empty, "A-", 0, 2).is_empty());
        assert!(hash_hits(&empty, "", 0, 1).is_empty(), "空库给空列表");

        let data = temp_data("a-prefix");
        note(
            &data.join("notes"),
            "P-一件事",
            "---\nsummary: 一件进行中的事\n---\n\n正文\n",
            Some(1),
        );
        let ui = ui_with(&data);
        assert!(hash_hits(&ui, "A-", 0, 2).is_empty());
    }

    /// 同一条篇经词条与笔记两路命中只出一条：全量走 `#词条名`，打 `#R-` 时走 `#R-篇名`。
    #[test]
    fn hash_entry_note_never_shows_twice() {
        let data = temp_data("dedupe");
        let notes = data.join("notes");
        note(
            &notes,
            "R-规则甲",
            "---\nentry: true\nsummary: 规则甲管什么。\ndate: 2026-12-01\n---\n\n正文\n",
            Some(1),
        );
        note(
            &notes,
            "R-notes档案",
            "---\ndate: 2026-12-02\n---\n\n笔记档案。\n",
            Some(2),
        );
        let ui = ui_with(&data);
        assert_eq!(
            shows(&hash_hits(&ui, "", 0, 1)),
            vec!["#R-notes档案", "#规则甲"]
        );
        assert_eq!(
            shows(&hash_hits(&ui, "R-", 0, 2)),
            vec!["#R-notes档案", "#R-规则甲"]
        );
        assert_eq!(
            shows(&hash_hits(&ui, "R-规", 0, 4)),
            vec!["#R-规则甲"],
            "打前缀时词条篇也在，改名形态不丢"
        );
    }

    /// 原有 R- 词条一条不丢：全量列表里每个词条名都在。
    #[test]
    fn hash_keeps_every_entry_term() {
        let data = temp_data("entries-kept");
        note(
            &data.join("notes"),
            "R-规则甲",
            "---\nentry: true\nsummary: 规则甲管什么。\n---\n\n正文\n",
            Some(1),
        );
        let ui = ui_with(&data);
        let all = shows(&hash_hits(&ui, "", 0, 1));
        assert!(
            all.contains(&"#规则甲".to_string()),
            "词条名原样保留：{all:?}"
        );
        assert!(ui.dictionary.lookup("规则甲").is_some(), "词条库照旧");
    }
}
