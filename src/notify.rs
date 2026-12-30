//! 执行器 → 用户的系统通知队列（`~/.rumi/notify/`），TUI 轮询后落成 `Entry::System` 一行。

use std::path::{Path, PathBuf};

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::theme::Palette;

/// 一次最多补显示多少条积压（更早的静默跳过，游标照推）。
pub(crate) const BACKLOG_CAP: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Notice { pub from: String, pub text: String, pub md: Option<String> }

fn compose(from: &str, text: &str, md: Option<&str>) -> String {
    let head = format!("通知｜{from}｜{text}");
    match md.filter(|p| !p.is_empty()) {
        Some(p) => format!("{head}　详情 {p}"),
        None => head,
    }
}

impl Notice {
    /// 系统消息正文：`通知｜<from>｜<text>　详情 <md>`（`.md` 路径可点开右侧栏）。
    pub(crate) fn line(&self) -> String {
        compose(&self.from, &self.text, self.md.as_deref())
    }
}

/// 同一来源在时间窗内合并后的行：`通知｜from｜合并 N 条｜<最新 text>　详情 md`。
pub(crate) fn merged_line(from: &str, text: &str, md: Option<&str>, count: usize) -> String {
    compose(from, &format!("合并 {count} 条｜{text}"), md)
}

/// 队列目录：`RUMI_NOTIFY_DIR` → `~/.rumi/notify`。
pub(crate) fn dir() -> PathBuf {
    std::env::var_os("RUMI_NOTIFY_DIR").map(PathBuf::from)
        .or_else(|| crate::data_dir().map(|d| d.join("notify")))
        .unwrap_or_else(|| PathBuf::from(".rumi/notify"))
}

/// 已读游标是最后一个处理过的文件名（`<epoch_ms>-<任意>.json` 按名排序即按时间）。
pub(crate) struct Inbox { dir: PathBuf, cursor: String }

impl Inbox {
    pub(crate) fn open() -> Self { Self::at(dir()) }

    pub(crate) fn at(dir: PathBuf) -> Self {
        let cursor = std::fs::read_to_string(dir.join(".cursor")).map(|s| s.trim().to_string()).unwrap_or_default();
        Self { dir, cursor }
    }

    /// 游标之后的新通知（按文件名序）；读不动的坏文件跳过，游标仍推进到最新。
    pub(crate) fn poll(&mut self) -> Vec<Notice> {
        let mut names: Vec<String> = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".json") && !n.starts_with('.')).collect(),
            Err(_) => return Vec::new(),
        };
        names.sort();
        let from = names.partition_point(|n| n.as_str() <= self.cursor.as_str());
        if from == names.len() { return Vec::new(); }
        let start = from.max(names.len().saturating_sub(BACKLOG_CAP));
        let out = names[start..].iter().filter_map(|n| read_notice(&self.dir.join(n))).collect();
        self.cursor = names[names.len() - 1].clone();
        let _ = std::fs::write(self.dir.join(".cursor"), &self.cursor);
        out
    }
}

fn read_notice(path: &Path) -> Option<Notice> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    let text = s("text").or_else(|| s("title"))?;
    Some(Notice { from: s("from").unwrap_or_else(|| "执行器".into()), text, md: s("md") })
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
    fn poll_is_ordered_cursored_and_idempotent() {
        let d = tmpdir("basic");
        std::fs::write(d.join("1798600002000-b.json"), r#"{"from":"dws","text":"第二条","md":"~/.rumi/notes/a.md"}"#).unwrap();
        std::fs::write(d.join("1798600001000-a.json"), r#"{"title":"第一条"}"#).unwrap();
        std::fs::write(d.join("1798600001500-bad.json"), "{not json").unwrap();
        std::fs::write(d.join(".tmp.json"), r#"{"text":"临时文件不该读"}"#).unwrap();

        let mut inbox = Inbox::at(d.clone());
        let got = inbox.poll();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].text, "第一条");
        assert_eq!(got[0].from, "执行器");
        assert_eq!(got[1], Notice { from: "dws".into(), text: "第二条".into(), md: Some("~/.rumi/notes/a.md".into()) });
        assert!(inbox.poll().is_empty(), "游标之后没有新文件就不该重复出");

        // 重启（重新 open）也不重放。
        assert!(Inbox::at(d.clone()).poll().is_empty());
        // 新到一条只出新的那条。
        std::fs::write(d.join("1798600003000-c.json"), r#"{"from":"watch","text":"第三条"}"#).unwrap();
        let got = Inbox::at(d.clone()).poll();
        assert_eq!(got.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), vec!["第三条"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn backlog_is_capped_and_cursor_advances() {
        let d = tmpdir("cap");
        for i in 0..(BACKLOG_CAP + 5) {
            std::fs::write(d.join(format!("{:013}-n{i}.json", 1798600000000u64 + i as u64)), format!(r#"{{"text":"n{i}"}}"#)).unwrap();
        }
        let mut inbox = Inbox::at(d.clone());
        let got = inbox.poll();
        assert_eq!(got.len(), BACKLOG_CAP);
        assert_eq!(got.first().map(|n| n.text.as_str()), Some("n5"));
        assert_eq!(got.last().map(|n| n.text.as_str()), Some(format!("n{}", BACKLOG_CAP + 4).as_str()));
        assert!(inbox.poll().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merged_line_marks_count_and_keeps_link() {
        assert_eq!(
            merged_line("dws", "钉钉新消息 1 条｜许倩", Some("~/.rumi/inbox/dingtalk/latest.md"), 3),
            "通知｜dws｜合并 3 条｜钉钉新消息 1 条｜许倩　详情 ~/.rumi/inbox/dingtalk/latest.md");
        assert_eq!(merged_line("dws", "t", None, 2), "通知｜dws｜合并 2 条｜t");
    }

    #[test]
    fn line_carries_md_and_spans_link_it() {
        let n = Notice { from: "dws".into(), text: "许倩 在群里 @你".into(), md: Some("~/.rumi/inbox/dingtalk/latest.md".into()) };
        let line = n.line();
        assert!(line.starts_with("通知｜dws｜许倩 在群里 @你"));
        assert!(line.ends_with("详情 ~/.rumi/inbox/dingtalk/latest.md"));
        let p = crate::theme::load();
        let spans = spans(&line, &p);
        let link = spans.iter().find(|s| s.content.trim_end() == "~/.rumi/inbox/dingtalk/latest.md").expect("md span");
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED) && link.style.fg == Some(p.mention));
        assert!(spans.iter().filter(|s| s.content != link.content).all(|s| s.style.fg == Some(p.dim)));
        // 没有 md 时不该出现「详情」。
        assert_eq!(Notice { from: "x".into(), text: "t".into(), md: None }.line(), "通知｜x｜t");
    }
}
