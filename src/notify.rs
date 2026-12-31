//! 执行器 → 用户的通知清单（`~/.rumi/notify/`）：一件待过目的事一个文件，TUI 每秒读全量当**现状**显示——
//! 没有已读、没有流水；源端有结论就把文件撤掉（协议见 `~/.rumi/executors/notify.py`）。
//! 底栏徽标按来源分档数条数（`dws 1 · goal 2`），点开右侧面板看全文。

use std::path::{Path, PathBuf};

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::theme::Palette;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Notice { pub from: String, pub text: String, pub md: Option<String> }

/// 右侧面板正文：清单逐条列成 markdown（行尾 `.md` 可点开各自详情）。
pub(crate) fn panel_markdown(notices: &[Notice]) -> String {
    if notices.is_empty() { return "# 通知\n\n暂无。\n".into(); }
    let mut out = format!("# 通知\n\n当前 {} 条（新到的在下面）；行尾 `.md` 可点开详情。\n\n", notices.len());
    for n in notices {
        let text = n.text.replace('\n', " ");
        out.push_str(&format!("- **{}**：{}", n.from, text.trim()));
        if let Some(md) = n.md.as_deref().filter(|m| !m.is_empty()) { out.push_str(&format!("　详情 {md}")); }
        out.push('\n');
    }
    out
}

/// 底栏徽标：按来源分档的条数（`dws 1 · goal 2`，按来源名排序，最多三档，多的收成 `+N`）；空清单返回空串（不画）。
pub(crate) fn badge(notices: &[Notice]) -> String {
    let mut groups: Vec<(String, usize)> = Vec::new();
    for n in notices {
        match groups.iter_mut().find(|(f, _)| *f == n.from) {
            Some((_, c)) => *c += 1,
            None => groups.push((n.from.clone(), 1)),
        }
    }
    if groups.is_empty() { return String::new(); }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let shown = groups.iter().take(3).map(|(f, c)| format!("{f} {c}")).collect::<Vec<_>>().join(" · ");
    let rest = groups.len().saturating_sub(3);
    if rest > 0 { format!("{shown} +{rest}") } else { shown }
}

/// 清单目录：`RUMI_NOTIFY_DIR` → `~/.rumi/notify`。
pub(crate) fn dir() -> PathBuf {
    std::env::var_os("RUMI_NOTIFY_DIR").map(PathBuf::from)
        .or_else(|| crate::data_dir().map(|d| d.join("notify")))
        .unwrap_or_else(|| PathBuf::from(".rumi/notify"))
}

/// 现在挂着的事：目录下 `*.json`（跳过 `.` 开头），`expires_at` 已过的不算；按 `at` 升序（同时刻按文件名）。
pub(crate) fn items() -> Vec<Notice> { items_at(&dir()) }

fn items_at(d: &Path) -> Vec<Notice> {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let mut rows: Vec<(u64, String, Notice)> = Vec::new();
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") || name.starts_with('.') { continue; }
        if let Some((at, n)) = read_notice(&e.path(), now_ms) { rows.push((at, name, n)); }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    rows.into_iter().map(|(_, _, n)| n).collect()
}

/// 读一条：坏文件、缺 `text`/`title`、已过期都跳过。
fn read_notice(path: &Path, now_ms: u64) -> Option<(u64, Notice)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    if v.get("expires_at").and_then(|x| x.as_u64()).is_some_and(|t| t <= now_ms) { return None; }
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    let text = s("text").or_else(|| s("title"))?;
    let at = v.get("at").and_then(|x| x.as_u64()).unwrap_or(0);
    Some((at, Notice { from: s("from").unwrap_or_else(|| "执行器".into()), text, md: s("md") }))
}

/// 系统消息的 spans：`.md` 目标用链接样式（与 markdown 渲染同色同下划线，点开走右侧栏），其余 dim。
pub(crate) fn spans(text: &str, palette: &Palette) -> Vec<Span<'static>> {
    let link = Style::default().fg(palette.mention).add_modifier(Modifier::UNDERLINED);
    let dim = Style::default().fg(palette.dim);
    text.split_inclusive(' ').map(|chunk| {
        let word = chunk.trim_end();
        let md = word.len() > 3 && word.to_ascii_lowercase().ends_with(".md");
        Span::styled(chunk.to_string(), if md { link } else { dim })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rumi-notify-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn items_are_a_snapshot_sorted_by_time_and_skip_expired() {
        let d = tmpdir("items");
        std::fs::write(d.join("goal-b.json"), r#"{"from":"goal","text":"第二条","at":2000,"md":"~/.rumi/notes/a.md"}"#).unwrap();
        std::fs::write(d.join("goal-a.json"), r#"{"title":"第一条","at":1000}"#).unwrap();
        std::fs::write(d.join("dws-x.json"), r#"{"from":"dws","text":"过期了","at":500,"expires_at":1}"#).unwrap();
        std::fs::write(d.join("goal-bad.json"), "{not json").unwrap();
        std::fs::write(d.join(".tmp.json"), r#"{"text":"临时文件不该读"}"#).unwrap();

        let got = items_at(&d);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].text, "第一条");
        assert_eq!(got[0].from, "执行器");
        assert_eq!(got[1], Notice { from: "goal".into(), text: "第二条".into(), md: Some("~/.rumi/notes/a.md".into()) });

        // 现状语义：文件删了（事情有结论）就不再出现，没有已读这回事。
        std::fs::remove_file(d.join("goal-a.json")).unwrap();
        assert_eq!(items_at(&d).len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn badge_groups_by_sender_and_names_them() {
        let n = |from: &str| Notice { from: from.into(), text: "x".into(), md: None };
        assert_eq!(badge(&[]), "", "清单空就不画");
        assert_eq!(badge(&[n("goal")]), "goal 1");
        assert_eq!(badge(&[n("goal"), n("dws"), n("goal")]), "dws 1 · goal 2", "按来源名排序、同一来源合并计数");
        assert_eq!(badge(&[n("c"), n("b"), n("a"), n("d")]), "a 1 · b 1 · c 1 +1", "最多三档，多的收成 +N");
    }

    #[test]
    fn panel_markdown_lists_each_notice_with_its_link() {
        assert_eq!(panel_markdown(&[]), "# 通知\n\n暂无。\n");
        let ns = vec![
            Notice { from: "dws".into(), text: "钉钉新消息 2 条".into(), md: Some("~/.rumi/inbox/latest.md".into()) },
            Notice { from: "goal".into(), text: "第一行\n第二行".into(), md: None },
        ];
        let md = panel_markdown(&ns);
        assert!(md.contains("当前 2 条"), "{md}");
        assert!(md.contains("- **dws**：钉钉新消息 2 条　详情 ~/.rumi/inbox/latest.md"), "{md}");
        assert!(md.contains("- **goal**：第一行 第二行"), "换行折成一行：{md}");
    }

    #[test]
    fn spans_style_md_link_and_dim_the_rest() {
        let line = "通知｜dws｜许倩 在群里 @你　详情 ~/.rumi/inbox/dingtalk/latest.md";
        let p = crate::theme::load();
        let spans = spans(line, &p);
        let link = spans.iter().find(|s| s.content.trim_end() == "~/.rumi/inbox/dingtalk/latest.md").expect("md span");
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED) && link.style.fg == Some(p.mention));
        assert!(spans.iter().filter(|s| s.content != link.content).all(|s| s.style.fg == Some(p.dim)));
    }
}
