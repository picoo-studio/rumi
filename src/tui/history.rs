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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PersistedEntry {
    User {
        text: String,
        ts: String,
    },
    Assistant {
        text: String,
        ts: String,
    },
    Tool {
        name: String,
        hint: String,
        done: bool,
        is_err: bool,
    },
    System {
        text: String,
    },
    Error {
        text: String,
    },
}

impl From<&Entry> for PersistedEntry {
    fn from(entry: &Entry) -> Self {
        match entry {
            Entry::User { text, ts } => Self::User {
                text: text.clone(),
                ts: ts.clone(),
            },
            Entry::Assistant { text, ts } => Self::Assistant {
                text: text.clone(),
                ts: ts.clone(),
            },
            Entry::Tool {
                name,
                hint,
                done,
                is_err,
                ..
            } => Self::Tool {
                name: name.clone(),
                hint: hint.clone(),
                done: *done,
                is_err: *is_err,
            },
            Entry::System(text) => Self::System { text: text.clone() },
            Entry::Error(text) => Self::Error { text: text.clone() },
        }
    }
}

impl From<PersistedEntry> for Entry {
    fn from(entry: PersistedEntry) -> Self {
        match entry {
            PersistedEntry::User { text, ts } => Self::User { text, ts },
            PersistedEntry::Assistant { text, ts } => Self::Assistant { text, ts },
            PersistedEntry::Tool {
                name,
                hint,
                done,
                is_err,
            } => Self::Tool {
                call_id: None,
                name,
                hint,
                done,
                is_err,
            },
            PersistedEntry::System { text } => Self::System(text),
            PersistedEntry::Error { text } => Self::Error(text),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedHistory {
    version: u32,
    #[serde(default)]
    entries: Vec<PersistedEntry>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    input_hist: Vec<String>,
}

pub(super) struct LoadedHistory {
    pub(super) entries: Vec<Entry>,
    pub(super) messages: Vec<Message>,
    pub(super) input_hist: Vec<String>,
}

impl Default for LoadedHistory {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            messages: Vec::new(),
            input_hist: Vec::new(),
        }
    }
}

/// Stable FNV-1a 64-bit hash so each workspace gets its own history file across runs.
fn workspace_key(cwd: &Path) -> String {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub(super) fn path_for(cwd: &Path) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join(".rumi")
            .join("history")
            .join(format!("{}.json", workspace_key(cwd)))
    } else {
        cwd.join(".rumi").join("history.json")
    }
}

pub(super) fn load(cwd: &Path) -> LoadedHistory {
    load_from(&path_for(cwd))
}

fn load_from(path: &Path) -> LoadedHistory {
    let Ok(raw) = fs::read_to_string(path) else {
        return LoadedHistory::default();
    };
    let Ok(parsed) = serde_json::from_str::<PersistedHistory>(&raw) else {
        return LoadedHistory::default();
    };
    if parsed.version != FORMAT_VERSION {
        return LoadedHistory::default();
    }
    LoadedHistory {
        entries: parsed.entries.into_iter().map(Entry::from).collect(),
        messages: parsed.messages,
        input_hist: parsed.input_hist,
    }
}

pub(super) fn save(
    cwd: &Path,
    entries: &[Entry],
    messages: &[Message],
    input_hist: &[String],
) -> Result<(), String> {
    save_to(&path_for(cwd), entries, messages, input_hist)
}

fn save_to(
    path: &Path,
    entries: &[Entry],
    messages: &[Message],
    input_hist: &[String],
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "历史文件路径没有父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("创建历史目录失败：{e}"))?;

    let start = input_hist.len().saturating_sub(MAX_INPUT_HIST);
    let payload = PersistedHistory {
        version: FORMAT_VERSION,
        entries: entries.iter().map(PersistedEntry::from).collect(),
        messages: messages.to_vec(),
        input_hist: input_hist[start..].to_vec(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|e| format!("序列化历史失败：{e}"))?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp = parent.join(format!(".history-{}-{nanos}.tmp", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&temp, path).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_res.map_err(|e| format!("保存历史失败：{e}"))
}

pub(super) fn clear(cwd: &Path) {
    clear_at(&path_for(cwd));
}

fn clear_at(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("rumi-history-test-{name}-{nanos}"))
            .join("hist.json")
    }

    #[test]
    fn round_trips_entries_messages_and_input_hist() {
        let path = temp_file("roundtrip");
        let entries = vec![
            Entry::User {
                text: "你好".into(),
                ts: "10:00:00".into(),
            },
            Entry::Tool {
                call_id: None,
                name: "read".into(),
                hint: "src/main.rs".into(),
                done: true,
                is_err: false,
            },
            Entry::Assistant {
                text: "你好，有什么需要？".into(),
                ts: "10:00:02".into(),
            },
            Entry::System("提示".into()),
            Entry::Error("出错".into()),
        ];
        let messages = vec![Message::from("你好"), Message::assistant("你好，有什么需要？")];
        let input_hist = vec!["你好".into(), "/tasks".into()];

        save_to(&path, &entries, &messages, &input_hist).unwrap();
        let loaded = load_from(&path);

        assert_eq!(loaded.entries.len(), entries.len());
        assert_eq!(loaded.messages, messages);
        assert_eq!(loaded.input_hist, input_hist);

        clear_at(&path);
        assert!(load_from(&path).entries.is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupted_or_wrong_version_returns_empty() {
        let path = temp_file("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not json").unwrap();
        assert!(load_from(&path).entries.is_empty());

        fs::write(&path, r#"{"version":99,"entries":[],"messages":[]}"#).unwrap();
        assert!(load_from(&path).entries.is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn workspace_key_is_deterministic() {
        let a = workspace_key(Path::new("."));
        let b = workspace_key(Path::new("."));
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
    }
}
