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
}

#[derive(Default)]
pub(super) struct LoadedHistory {
    pub(super) entries: Vec<Entry>,
    pub(super) messages: Vec<Message>,
    pub(super) input_hist: Vec<String>,
}

/// Stable FNV-1a 64-bit hash so each workspace gets its own history file across runs.
fn workspace_key(cwd: &Path) -> String {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let h = canonical.to_string_lossy().bytes().fold(0xcbf2_9ce4_8422_2325u64, |acc, b| {
        (acc ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{h:016x}")
}

pub(super) fn path_for(cwd: &Path) -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".rumi/history").join(format!("{}.json", workspace_key(cwd))))
        .unwrap_or_else(|| cwd.join(".rumi/history.json"))
}

pub(super) fn load(cwd: &Path) -> LoadedHistory { load_from(&path_for(cwd)) }

fn load_from(path: &Path) -> LoadedHistory {
    let Some(parsed) = fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<PersistedHistory>(&s).ok()) else {
        return LoadedHistory::default();
    };
    if parsed.version != FORMAT_VERSION { return LoadedHistory::default(); }
    LoadedHistory { entries: parsed.entries, messages: parsed.messages, input_hist: parsed.input_hist }
}

pub(super) fn save(cwd: &Path, entries: &[Entry], messages: &[Message], input_hist: &[String]) -> Result<(), String> {
    save_to(&path_for(cwd), entries, messages, input_hist)
}

fn save_to(path: &Path, entries: &[Entry], messages: &[Message], input_hist: &[String]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "历史文件路径没有父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("创建历史目录失败：{e}"))?;
    let start = input_hist.len().saturating_sub(MAX_INPUT_HIST);
    let bytes = serde_json::to_vec(&PersistedHistory {
        version: FORMAT_VERSION,
        entries: entries.to_vec(),
        messages: messages.to_vec(),
        input_hist: input_hist[start..].to_vec(),
    }).map_err(|e| format!("序列化历史失败：{e}"))?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let temp = parent.join(format!(".history-{}-{nanos}.tmp", std::process::id()));
    let res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
        f.write_all(&bytes).and_then(|()| f.sync_all()).map_err(|e| e.to_string())?;
        fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if res.is_err() { let _ = fs::remove_file(&temp); }
    res.map_err(|e| format!("保存历史失败：{e}"))
}

pub(super) fn clear(cwd: &Path) { let _ = fs::remove_file(path_for(cwd)); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_bad_files() {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rumi-history-test-{n}/hist.json"));
        let entries = vec![
            Entry::User { text: "你好".into(), ts: "10:00:00".into() },
            Entry::Tool { call_id: None, name: "read".into(), hint: "src/main.rs".into(), done: true, is_err: false },
            Entry::Assistant { text: "你好，有什么需要？".into(), ts: "10:00:02".into() },
            Entry::System { text: "提示".into() },
            Entry::Error { text: "出错".into() },
        ];
        let messages = vec![Message::from("你好"), Message::assistant("你好，有什么需要？")];
        let input_hist = vec!["你好".into(), "/tasks".into()];
        save_to(&path, &entries, &messages, &input_hist).unwrap();
        let loaded = load_from(&path);
        assert_eq!((loaded.entries.len(), loaded.messages, loaded.input_hist), (entries.len(), messages, input_hist));

        fs::write(&path, "{not json").unwrap();
        assert!(load_from(&path).entries.is_empty());
        fs::write(&path, r#"{"version":99,"entries":[],"messages":[]}"#).unwrap();
        assert!(load_from(&path).entries.is_empty());
        assert_eq!(workspace_key(Path::new(".")).len(), 16);
        assert_eq!(workspace_key(Path::new(".")), workspace_key(Path::new(".")));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
