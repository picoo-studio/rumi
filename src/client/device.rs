//! Stable device label for multi-device presence.
//!
//! The label is not a login. Unqualified dispatch still uses the person's name;
//! device-qualified agent addresses select one matching live connection.
//! The label also lets a reconnect replace the old socket instead of looking
//! like someone new.
//!
//! Limits:
//! - The label is stored in `{data}/device`. The first launch copies the
//!   hostname into that file. Later launches keep the file, so a hostname
//!   change does not by itself mint a new device.
//! - Deleting the file, or joining with an empty label, drops that memory.
//!   An empty label cannot be matched: a second join of the same name is
//!   still `名字已被占用`.
//! - A client may also send a per-process `session`. The same name, label,
//!   and session are one seat: a reconnect replaces that socket only. In-flight
//!   work on that socket is cancelled, the same as a disconnect. The name stays
//!   the assign target, and the room does not get a second "进入".
//! - A different session is another live seat of the same person, even on the
//!   same label. The later join does not kick the earlier one and does not
//!   drop its unread frames. This is how a runner and a person can both be
//!   open on one machine.
//! - An empty session keeps the old rule: the same name and label are one
//!   seat, and the newer socket replaces the older one.
//! - A different label is a second live client (MacBook and Pixel). Presence
//!   lists both. Dispatch still goes to the seat that joined with `agent`
//!   (the desktop), preferring the one that holds the name.
//! - Silent joins ignore the label and stay out of presence.

use std::path::{Path, PathBuf};

use crate::protocol::ClientKind;
use serde::{Deserialize, Serialize};

const MAX_CHARS: usize = 32;

pub fn kind_label(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Desktop => "桌面",
        ClientKind::Phone => "手机",
        ClientKind::Unknown => "未知",
    }
}

/// `桌面 · MacBook`, or just `手机` when the label is empty.
pub fn presence_label(kind: ClientKind, device: &str) -> String {
    let kind = kind_label(kind);
    if device.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} · {device}")
    }
}

/// Suffix for enter/leave lines. Empty when the client sent neither a label nor a kind,
/// so old rows stay `{name} 进入`.
pub fn presence_suffix(kind: ClientKind, device: &str) -> String {
    if device.is_empty() && kind == ClientKind::Unknown {
        String::new()
    } else {
        format!("（{}）", presence_label(kind, device))
    }
}

/// Same limits as a device label. Session ids are generated, not displayed.
pub fn normalize_session(raw: &str) -> String {
    normalize_device(raw)
}

/// Trim, drop `/` and control characters, collapse whitespace, cap at 32 characters.
pub fn normalize_device(raw: &str) -> String {
    let mut out = String::new();
    let mut spaced = false;
    for c in raw.chars() {
        if c.is_control() || c == '/' {
            continue;
        }
        if c.is_whitespace() {
            spaced = !out.is_empty();
            continue;
        }
        if spaced {
            out.push(' ');
            spaced = false;
        }
        out.push(c);
        if out.chars().count() >= MAX_CHARS {
            break;
        }
    }
    out
}

/// Label remembered for this data directory. See the module docs for the limits.
pub fn stable_device(data: &Path) -> String {
    let path = data.join("device");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let label = normalize_device(&text);
        if !label.is_empty() {
            return label;
        }
    }
    let label = hostname_label();
    if label.is_empty() {
        return String::new();
    }
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(path, &label);
    label
}

fn hostname_label() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
        let label = normalize_device(&text);
        if !label.is_empty() {
            return label;
        }
    }
    let output = std::process::Command::new("hostname").arg("-s").output();
    let Ok(output) = output else {
        return String::new();
    };
    if !output.status.success() {
        return String::new();
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return String::new();
    };
    normalize_device(&text)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct LinkedDevices {
    pub synced_ms: u64,
    pub devices: Vec<String>,
}

pub(crate) fn linked_devices_path(data: &Path) -> PathBuf {
    data.join("linked-devices.json")
}

pub(crate) fn linked_device_count(data: &Path) -> usize {
    load_linked_devices(data).devices.len()
}

pub(crate) fn load_linked_devices(data: &Path) -> LinkedDevices {
    let path = linked_devices_path(data);
    let Ok(bytes) = std::fs::read(path) else {
        return LinkedDevices::default();
    };
    serde_json::from_slice::<LinkedDevices>(&bytes).unwrap_or_default()
}

pub(crate) fn save_linked_devices(data: &Path, devices: Vec<String>) -> Result<usize, String> {
    let mut list: Vec<String> = devices
        .into_iter()
        .map(|raw| normalize_device(&raw))
        .filter(|label| !label.is_empty())
        .collect();
    list.sort();
    list.dedup();

    let payload = LinkedDevices {
        synced_ms: crate::protocol::now_ms(),
        devices: list,
    };
    let bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("序列化 linked-devices 失败: {e}"))?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let path = linked_devices_path(data);
    let tmp = data.join("linked-devices.json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("写入配置失败: {e}")
    })?;
    Ok(payload.devices.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_keeps_a_short_readable_label() {
        assert_eq!(normalize_device("  MacBook   Pro "), "MacBook Pro");
        assert_eq!(normalize_device("Pixel/8"), "Pixel8");
        assert_eq!(normalize_device("a\nb"), "ab");
        assert!(normalize_device("   ").is_empty());
        assert_eq!(normalize_device(&"机".repeat(40)).chars().count(), 32);
    }

    #[test]
    fn suffix_is_empty_only_for_legacy_joins() {
        assert!(presence_suffix(ClientKind::Unknown, "").is_empty());
        assert_eq!(
            presence_suffix(ClientKind::Desktop, "MacBook"),
            "（桌面 · MacBook）"
        );
        assert_eq!(presence_suffix(ClientKind::Phone, ""), "（手机）");
        assert_eq!(
            presence_suffix(ClientKind::Unknown, "Fold"),
            "（未知 · Fold）"
        );
    }

    #[test]
    fn stable_device_reuses_the_file() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-device-{}-{}",
            std::process::id(),
            normalize_device("x")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("device"), "Pixel\n").unwrap();
        assert_eq!(stable_device(&dir), "Pixel");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_devices_roundtrip_keeps_unique_labels() {
        let dir = std::env::temp_dir().join(format!("rumi-linked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let count = save_linked_devices(
            &dir,
            vec![
                " Mac Studio ".into(),
                "Mac Studio".into(),
                "SMC/20502".into(),
            ],
        )
        .unwrap();
        assert_eq!(count, 2);
        let saved = load_linked_devices(&dir);
        assert_eq!(saved.devices, vec!["Mac Studio", "SMC20502"]);
        assert_eq!(linked_device_count(&dir), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
