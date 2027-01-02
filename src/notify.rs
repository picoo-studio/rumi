//! 执行器 → 用户的通知清单（`~/.rumi/notify/`）：一件待过目的事一个文件，TUI 每秒读全量当**现状**显示——
//! 没有已读、没有流水；源端有结论就把文件撤掉（协议见 `~/.rumi/executors/notify.py`）。
//! 底栏徽标按来源分档数条数（`dws 1 · goal 2`），点开右侧面板看全文。

use std::path::{Path, PathBuf};


#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Notice { pub from: String, pub text: String, pub md: Option<String> }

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

/// 清单目录：`RUMI_NOTIFY_DIR` → `paths.notify` → `~/.rumi/notify`。
pub(crate) fn dir() -> PathBuf {
    std::env::var_os("RUMI_NOTIFY_DIR").map(PathBuf::from)
        .or_else(|| crate::config::paths("notify"))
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
}
