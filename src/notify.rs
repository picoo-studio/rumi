//! 执行器 → 用户的系统通知队列（`~/.rumi/notify/`）：TUI 轮询后存进内存队列、底栏徽标显示未读数，点开看右侧面板。

use std::path::{Path, PathBuf};

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::theme::Palette;

/// 一次最多补显示多少条积压（更早的静默跳过，游标照推）。
pub(crate) const BACKLOG_CAP: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Notice { pub from: String, pub text: String, pub md: Option<String> }

/// 右侧面板正文：队列里的通知逐条列成 markdown（行尾 `.md` 可点开各自详情）。
pub(crate) fn panel_markdown(notices: &[Notice]) -> String {
    if notices.is_empty() { return "# 提醒\n\n暂无提醒。\n".into(); }
    let mut out = format!("# 提醒\n\n最近 {} 条（新的在下面）；行尾 `.md` 可点开详情。\n\n", notices.len());
    for n in notices {
        let text = n.text.replace('\n', " ");
        out.push_str(&format!("- **{}**：{}", n.from, text.trim()));
        if let Some(md) = n.md.as_deref().filter(|m| !m.is_empty()) { out.push_str(&format!("　详情 {md}")); }
        out.push('\n');
    }
    out
}

/// 队列目录：`RUMI_NOTIFY_DIR` → `~/.rumi/notify`。
pub(crate) fn dir() -> PathBuf {
    std::env::var_os("RUMI_NOTIFY_DIR").map(PathBuf::from)
        .or_else(|| crate::data_dir().map(|d| d.join("notify")))
        .unwrap_or_else(|| PathBuf::from(".rumi/notify"))
}

/// 投递游标是最后一个处理过的文件名（`<epoch_ms>-<任意>.json` 按名排序即按时间）；
/// 已读游标 `.read` 是用户看过到哪一条——**未读数＝它之后的文件数（与磁盘一致：清理、重启都不会回到旧数字）**。
pub(crate) struct Inbox { dir: PathBuf, cursor: String, read: String }

impl Inbox {
    pub(crate) fn open() -> Self { Self::at(dir()) }

    pub(crate) fn at(dir: PathBuf) -> Self {
        let read_stamp = |name: &str| std::fs::read_to_string(dir.join(name)).map(|s| s.trim().to_string()).unwrap_or_default();
        let (cursor, read) = (read_stamp(".cursor"), read_stamp(".read"));
        Self { dir, cursor, read }
    }

    /// 队列里的通知文件名（按名排序＝按时间）。
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".json") && !n.starts_with('.')).collect(),
            Err(_) => return Vec::new(),
        };
        names.sort();
        names
    }

    /// 游标之后的新通知（按文件名序）；读不动的坏文件跳过，游标仍推进到最新。
    pub(crate) fn poll(&mut self) -> Vec<Notice> {
        let names = self.names();
        let from = names.partition_point(|n| n.as_str() <= self.cursor.as_str());
        if from == names.len() { return Vec::new(); }
        let start = from.max(names.len().saturating_sub(BACKLOG_CAP));
        let out = names[start..].iter().filter_map(|n| read_notice(&self.dir.join(n))).collect();
        self.cursor = names[names.len() - 1].clone();
        let _ = std::fs::write(self.dir.join(".cursor"), &self.cursor);
        out
    }

    /// 未读＝`.read` 之后的文件数（底栏徽标数字的唯一来源）。
    pub(crate) fn unread(&self) -> usize { self.names().iter().filter(|n| n.as_str() > self.read.as_str()).count() }

    /// `.read` 之后的最近 `limit` 条正文（面板内容也以磁盘为准：重启后未读仍看得到）。
    pub(crate) fn unread_notices(&self, limit: usize) -> Vec<Notice> {
        let names = self.names();
        let from = names.partition_point(|n| n.as_str() <= self.read.as_str());
        let start = from.max(names.len().saturating_sub(limit));
        names[start..].iter().filter_map(|n| read_notice(&self.dir.join(n))).collect()
    }

    /// 面板展开＝已看到最新：写 `.read`（不改 `.cursor`，不会重放进对话流）。
    pub(crate) fn mark_read(&mut self) {
        if let Some(last) = self.names().last() {
            self.read = last.clone();
            let _ = std::fs::write(self.dir.join(".read"), &self.read);
        }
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
    fn unread_is_derived_from_disk_not_from_memory() {
        let d = tmpdir("unread");
        std::fs::write(d.join("1798600001000-a.json"), r#"{"text":"第一条"}"#).unwrap();
        std::fs::write(d.join("1798600002000-b.json"), r#"{"text":"第二条"}"#).unwrap();
        let mut inbox = Inbox::at(d.clone());
        assert_eq!(inbox.unread(), 2, "没有 .read 时全部算未读");
        inbox.poll();
        assert_eq!(inbox.unread(), 2, "投递不改变未读（未读＝用户看过没有）");
        inbox.mark_read();
        assert_eq!(inbox.unread(), 0, "展开面板＝已读，落到 .read");
        assert_eq!(Inbox::at(d.clone()).unread(), 0, "重启也不回到旧数字");
        std::fs::write(d.join("1798600003000-c.json"), r#"{"text":"第三条"}"#).unwrap();
        assert_eq!(Inbox::at(d.clone()).unread(), 1, "新到一条只多 1");
        assert_eq!(Inbox::at(d.clone()).unread_notices(10).len(), 1, "面板内容也只列未读的");
        std::fs::remove_file(d.join("1798600003000-c.json")).unwrap();
        assert_eq!(Inbox::at(d.clone()).unread(), 0, "磁盘上删了，未读随之归零");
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
    fn panel_markdown_lists_each_notice_with_its_link() {
        assert_eq!(panel_markdown(&[]), "# 提醒\n\n暂无提醒。\n");
        let ns = vec![
            Notice { from: "dws".into(), text: "钉钉新消息 2 条".into(), md: Some("~/.rumi/inbox/latest.md".into()) },
            Notice { from: "goal".into(), text: "第一行\n第二行".into(), md: None },
        ];
        let md = panel_markdown(&ns);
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
