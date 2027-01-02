//! Per-workspace persistent chat history (`~/.rumi/history/<cwd-hash>.json`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rig_core::message::Message;
use serde::{Deserialize, Serialize};

use super::app::Entry;

const FORMAT_VERSION: u32 = 1;
const MAX_INPUT_HIST: usize = 200;

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedHistory {
    version: u32,
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    input_hist: Vec<String>,
    /// 上次会话的上下文长度（最近一次模型调用的输入 token）；重启就先把原来的数摆回去，不等下一轮。
    #[serde(default)]
    context_tokens: u64,
}

#[derive(Default)]
pub(crate) struct LoadedHistory {
    pub(super) entries: Vec<Entry>,
    pub(crate) messages: Vec<Message>,
    pub(super) input_hist: Vec<String>,
    pub(super) context_tokens: u64,
}

/// Stable FNV-1a 64-bit hash so each workspace gets its own history file across runs.
pub(crate) fn workspace_key(cwd: &Path) -> String {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    hash64(&canonical.to_string_lossy())
}

fn hash64(text: &str) -> String {
    let h = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |acc, b| (acc ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

/// 会话 key：同一工作区可以并排开多个会话——靠 tmux 会话或 `RUMI_SESSION` 区分；
/// 两者都没设时退回工作区 key（与旧行为一致）。同一 tmux 会话里多设备 attach 的是同一个进程，自然同一个会话。
pub(crate) fn session_key(cwd: &Path) -> String {
    session_key_with(cwd, std::env::var("RUMI_SESSION").ok().as_deref(), std::env::var("TMUX").ok().as_deref())
}

fn session_key_with(cwd: &Path, rumi_session: Option<&str>, tmux: Option<&str>) -> String {
    let base = workspace_key(cwd);
    let clean = |v: &str| v.trim().to_string();
    if let Some(name) = rumi_session.map(clean).filter(|s| !s.is_empty()) {
        return hash64(&format!("{base}|name:{name}"));
    }
    match tmux.map(clean).filter(|s| !s.is_empty()) {
        Some(t) => hash64(&format!("{base}|tmux:{t}")),
        None => base,
    }
}

fn history_path(cwd: &Path, key: &str) -> PathBuf {
    crate::config::dir("history", "history").map(|d| d.join(format!("{key}.json"))).unwrap_or_else(|| cwd.join(".rumi/history.json"))
}

pub(super) fn path_for(cwd: &Path) -> PathBuf { history_path(cwd, &session_key(cwd)) }

fn base_path(cwd: &Path) -> PathBuf { history_path(cwd, &workspace_key(cwd)) }

/// 会话历史：先读本会话文件；新开的会话还没有自己的文件时，以工作区历史作底（换会话不丢旧对话）。
pub(crate) fn load(cwd: &Path) -> LoadedHistory {
    let path = path_for(cwd);
    if path.exists() { return load_from(&path); }
    let base = base_path(cwd);
    if base != path { return load_from(&base); }
    LoadedHistory::default()
}

fn load_from(path: &Path) -> LoadedHistory {
    let Some(parsed) = fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<PersistedHistory>(&s).ok()) else {
        return LoadedHistory::default();
    };
    if parsed.version != FORMAT_VERSION { return LoadedHistory::default(); }
    LoadedHistory { entries: parsed.entries.into_iter().filter(persisted).collect(), messages: parsed.messages, input_hist: parsed.input_hist, context_tokens: parsed.context_tokens }
}

/// 进历史文件的条目：临时提示（`Entry::Hint`）不落盘，重启后不存在；
/// `Entry::System` 只留真事件（目前唯一来源是「上下文已压缩：…」）——
/// 旧版本把操作反馈（已停止本轮、正在编译更新…）也写成了 System，读写两头都丢掉。
fn persisted(e: &Entry) -> bool {
    match e {
        Entry::Hint { .. } => false,
        Entry::System { text } => text.starts_with("上下文已压缩"),
        _ => true,
    }
}

pub(super) fn save(cwd: &Path, entries: &[Entry], messages: &[Message], input_hist: &[String], context_tokens: u64) -> Result<(), String> {
    save_to(&path_for(cwd), entries, messages, input_hist, context_tokens)
}

fn save_to(path: &Path, entries: &[Entry], messages: &[Message], input_hist: &[String], context_tokens: u64) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "对话记录路径异常".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("无法创建对话记录目录：{e}"))?;
    let start = input_hist.len().saturating_sub(MAX_INPUT_HIST);
    let bytes = serde_json::to_vec(&PersistedHistory {
        version: FORMAT_VERSION,
        entries: entries.iter().filter(|e| persisted(e)).cloned().collect(),
        messages: messages.to_vec(),
        input_hist: input_hist[start..].to_vec(),
        context_tokens,
    }).map_err(|e| format!("保存对话记录失败：{e}"))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let temp = parent.join(format!(".history-{}-{nanos}.tmp", std::process::id()));
    let res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
        f.write_all(&bytes).and_then(|()| f.sync_all()).map_err(|e| e.to_string())?;
        fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if res.is_err() { let _ = fs::remove_file(&temp); }
    res.map_err(|e| format!("保存对话记录失败：{e}"))
}

/// 把一份历史文件挪进同目录下的 `archive/`（不删除）；重名时加序号。返回归档路径。
fn archive_file(path: &Path) -> Option<PathBuf> {
    if !path.exists() { return None; }
    let dir = path.parent()?.join("archive");
    fs::create_dir_all(&dir).ok()?;
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    for n in 0..1000u32 {
        let name = if n == 0 { format!("{stem}-{secs}.json") } else { format!("{stem}-{secs}-{n}.json") };
        let target = dir.join(name);
        if target.exists() { continue; }
        return fs::rename(path, &target).ok().map(|()| target);
    }
    None
}

/// `/clear` 的落盘：把当前会话历史归档到 `history/archive/`，不删除（旧对话还能找回）。
pub(crate) fn archive(cwd: &Path) -> Option<PathBuf> { archive_file(&path_for(cwd)) }

/// `/copy` 要复制的文字：`all` 取整段对话，数字取倒数第 n 条 rumi 回复（缺省 1）。
/// 取内存里的原始 Markdown，而不是屏上重排过的样子；工具行不进剪贴板。
pub(super) fn copy_text(arg: &str, entries: &[Entry]) -> String {
    if arg == "all" {
        return entries.iter().filter_map(|e| match e {
            Entry::User { text, .. } => Some(format!("我：{text}")),
            Entry::Assistant { text, .. } => Some(format!("rumi：{text}")),
            Entry::System { text } | Entry::Error { text } => Some(format!("· {text}")),
            Entry::Hint { .. } | Entry::Tool { .. } => None,
        }).collect::<Vec<_>>().join("\n\n");
    }
    let n = arg.parse::<usize>().unwrap_or(1).max(1);
    entries.iter().rev().filter_map(|e| match e { Entry::Assistant { text, .. } => Some(text.as_str()), _ => None }).nth(n - 1).unwrap_or("").to_string()
}

/// 列出或搜索本地历史与归档（不跑 shell 扫盘）：空参数列最近 12 份会话，带关键词按条搜 User/Assistant 原文。
pub(super) fn search_markdown(query: &str, cwd: &Path) -> String {
    let Some(dir) = path_for(cwd).parent().map(Path::to_path_buf) else { return "找不到历史目录".into(); };
    search_in_dir(&dir, query)
}

fn search_in_dir(dir: &Path, query: &str) -> String {
    let mut files: Vec<(SystemTime, bool, PathBuf)> = Vec::new();
    for (sub, archived) in [(dir.to_path_buf(), false), (dir.join("archive"), true)] {
        let Ok(rd) = fs::read_dir(&sub) else { continue };
        for ent in rd.filter_map(Result::ok) {
            let p = ent.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") { continue; }
            let mtime = ent.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            files.push((mtime, archived, p));
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    if files.is_empty() { return "还没有任何历史记录。".into(); }
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        let mut lines = vec![format!("最近历史（共 {} 份，显示前 12 份；用 `/history <关键词>` 搜索）：", files.len())];
        for (_, archived, p) in files.iter().take(12) {
            let d = load_from(p);
            let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("?");
            let tag = if *archived { "归档" } else { "活跃" };
            let first = d.entries.iter().find_map(|e| match e { Entry::User { text } => Some(text.as_str()), _ => None }).unwrap_or("（空）");
            let snip: String = first.replace('\n', " ").chars().take(48).collect();
            lines.push(format!("- [{tag}] `{name}` · {} 条 · {}K tok · {snip}", d.entries.len(), d.context_tokens / 1000));
        }
        return lines.join("\n");
    }
    let mut hits = Vec::new();
    for (_, archived, p) in &files {
        let d = load_from(p);
        let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("?");
        let tag = if *archived { "归档" } else { "活跃" };
        for e in &d.entries {
            let (role, text) = match e {
                Entry::User { text } => ("我", text.as_str()),
                Entry::Assistant { text } => ("回复", text.as_str()),
                _ => continue,
            };
            if text.to_lowercase().contains(&needle) {
                let snip: String = text.replace('\n', " ").chars().take(90).collect();
                hits.push(format!("- [{tag}] `{name}` · **{role}**：{snip}"));
                if hits.len() >= 20 { break; }
            }
        }
        if hits.len() >= 20 { break; }
    }
    if hits.is_empty() { return format!("历史与归档里没有找到 `{query}`。"); }
    format!("搜到 {} 条匹配 `{query}`（最多列 20 条）：\n{}", hits.len(), hits.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_archives_instead_of_deleting() {
        let dir = std::env::temp_dir().join(format!("rumi-history-archive-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc.json");
        assert!(archive_file(&path).is_none(), "不存在的文件归档返回 None 不报错");
        fs::write(&path, "{\"entries\":[1]}").unwrap();
        let archived = archive_file(&path).expect("应归档");
        assert!(!path.exists(), "原文件被挪走");
        assert!(archived.starts_with(dir.join("archive")), "归到 archive/ 下：{}", archived.display());
        assert_eq!(fs::read_to_string(&archived).unwrap(), "{\"entries\":[1]}", "内容原样保留");
        // 同秒再归档一次：自动加序号不覆盖。
        fs::write(&path, "{\"entries\":[2]}").unwrap();
        let second = archive_file(&path).expect("第二次也要归档");
        assert_ne!(archived, second, "重名要加序号");
        assert_eq!(fs::read_to_string(&second).unwrap(), "{\"entries\":[2]}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_text_takes_last_reply_or_whole_transcript() {
        let a = |x: &str| Entry::Assistant { text: x.into() };
        let e = [Entry::User { text: "问".into() }, Entry::Tool { call_id: None, name: "shell".into(), hint: "ls".into(), done: true, is_err: false }, a("一"), a("二")];
        assert_eq!(copy_text("", &e), "二");
        assert_eq!(copy_text("2", &e), "一");
        assert_eq!(copy_text("9", &e), "");
        assert_eq!(copy_text("all", &e), "我：问\n\nrumi：一\n\nrumi：二");
    }

    #[test]
    fn hints_are_not_persisted() {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rumi-history-hint-{n}/hist.json"));
        let entries = vec![
            Entry::User { text: "问".into() },
            Entry::Hint { text: "已复制 3 字".into() },
            Entry::Hint { text: "已停止本轮".into() },
            Entry::System { text: "上下文已压缩：较早的 2 条消息 → 摘要，保留最近 4 条原文".into() },
            Entry::System { text: "已停止本轮".into() },
        ];
        save_to(&path, &entries, &[], &[], 0).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.entries.len(), 2, "临时提示（含旧版本写的已停止本轮 System）不落盘，重启后不存在：{:?}", loaded.entries);
        assert!(matches!(&loaded.entries[1], Entry::System { text } if text.starts_with("上下文已压缩")), "压缩记录照旧保留");
        let all = copy_text("all", &entries);
        assert!(!all.contains("已复制 3 字"), "/copy all 不把临时提示带进去：{all}");
        assert!(all.contains("上下文已压缩"), "记录性 System 照带：{all}");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn round_trips_and_rejects_bad_files() {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rumi-history-test-{n}/hist.json"));
        let entries = vec![
            Entry::User { text: "你好".into() },
            Entry::Tool { call_id: None, name: "read".into(), hint: "src/main.rs".into(), done: true, is_err: false },
            Entry::Assistant { text: "你好，有什么需要？".into() },
            Entry::System { text: "上下文已压缩：较早的 2 条消息 → 摘要，保留最近 4 条原文".into() },
            Entry::Error { text: "出错".into() },
        ];
        let messages = vec![Message::from("你好"), Message::assistant("你好，有什么需要？")];
        let input_hist = vec!["你好".into(), "/tasks".into()];
        save_to(&path, &entries, &messages, &input_hist, 93_200).unwrap();
        let loaded = load_from(&path);
        assert_eq!((loaded.entries.len(), loaded.messages, loaded.input_hist), (entries.len(), messages, input_hist));
        assert_eq!(loaded.context_tokens, 93_200, "上下文长度随历史落盘，重启不用等下一轮");

        fs::write(&path, "{not json").unwrap();
        assert!(load_from(&path).entries.is_empty());
        fs::write(&path, r#"{"version":99,"entries":[],"messages":[]}"#).unwrap();
        assert!(load_from(&path).entries.is_empty());
        assert_eq!(workspace_key(Path::new(".")).len(), 16);
        assert_eq!(workspace_key(Path::new(".")), workspace_key(Path::new(".")));
        assert_eq!(session_key_with(Path::new("."), None, None), workspace_key(Path::new(".")));
        assert_ne!(session_key_with(Path::new("."), None, Some("/tmp/tmux-1/default,1,0")), workspace_key(Path::new(".")));
        assert_eq!(session_key_with(Path::new("."), None, Some("a")), session_key_with(Path::new("."), None, Some("a")));
        assert_ne!(session_key_with(Path::new("."), None, Some("a")), session_key_with(Path::new("."), None, Some("b")));
        assert_eq!(session_key_with(Path::new("."), Some("x"), Some("a")), session_key_with(Path::new("."), Some("x"), None));
        assert_eq!(session_key_with(Path::new("."), Some("x"), None).len(), 16);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn search_in_dir_lists_and_matches_active_and_archived() {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("rumi-hsearch-{n}"));
        let arch = dir.join("archive");
        fs::create_dir_all(&arch).unwrap();
        save_to(&dir.join("active.json"), &[Entry::User { text: "修一下滚动条".into() }], &[], &[], 42_000).unwrap();
        save_to(&arch.join("old-1.json"), &[Entry::Assistant { text: "已处理 滚动跳出 问题".into() }], &[], &[], 120_000).unwrap();
        let list = search_in_dir(&dir, "");
        assert!(list.contains("active") && list.contains("old-1"));
        let hit = search_in_dir(&dir, "滚动");
        assert!(hit.contains("修一下滚动条") && hit.contains("滚动跳出"));
        let _ = fs::remove_dir_all(&dir);
    }
}
