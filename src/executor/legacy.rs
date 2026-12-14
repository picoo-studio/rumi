//! Read-only compatibility for legacy executor data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{duty, read_optional, safe_id, Manifest};

pub(super) fn manifests(data: &Path) -> Result<BTreeMap<String, Manifest>, String> {
    let path = data.join("log/bot/bots.json");
    let Some(text) = read_optional(&path)? else {
        return Ok(BTreeMap::new());
    };
    let entries: Vec<Manifest> = serde_json::from_str(&text)
        .map_err(|error| format!("解析旧身份文件 {} 失败：{error}", path.display()))?;
    Ok(entries
        .into_iter()
        .filter(|entry| safe_id(&entry.id))
        .map(|mut entry| {
            entry.local = true;
            (entry.id.clone(), entry)
        })
        .collect())
}

fn duty_path(data: &Path, id: &str) -> PathBuf {
    data.join("bots").join(id).join("duty.md")
}

pub(super) fn read_duty(data: &Path, id: &str) -> Result<Option<String>, String> {
    read_optional(&duty_path(data, id))
}

pub(super) fn preserve_duty(data: &Path, id: &str) -> Result<(), String> {
    let id = duty::normalized(id);
    if duty_path(data, id).is_file() && !duty::path(data, id)?.exists() {
        if let Some(text) = read_duty(data, id)? {
            duty::write(data, id, &text)?;
        }
    }
    Ok(())
}
