//! Executor identity and configuration. The Hub owns dispatch and runtime placement.

mod duty;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rumi_core::protocol::{is_rumi, valid_name, RUMI};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::presentation::links::{LinkResolver, LinkRule};

pub(crate) use duty::{executor_prompt, prompt_for, sync_duties};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Manifest {
    id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    display_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    usage: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    rules_scope: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    link_rules: Vec<LinkRule>,
    local: bool,
    archived: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub(crate) fn load_link_resolver(data: &Path) -> LinkResolver {
    let mut declarations = Vec::new();
    for id in logged(data, manifest_ids(data)) {
        let Some(entry) = logged(data, read_manifest(data, &id)) else {
            continue;
        };
        if entry.link_rules.is_empty() {
            continue;
        }
        let path = directory(data, &id).join("executor.json");
        match fs::metadata(&path).and_then(|meta| meta.modified()) {
            Ok(modified) => declarations.push((modified, id, entry.link_rules)),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("读取 {} 的声明时间失败：{error}", path.display()),
                );
            }
        }
    }
    declarations.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let mut resolver = LinkResolver::default();
    for (_, id, rules) in declarations {
        for (index, rule) in rules.into_iter().enumerate() {
            if let Err(error) = resolver.add(rule) {
                crate::log_err(
                    data,
                    &format!("执行器 {id} 的 link_rules[{index}] 无效：{error}"),
                );
            }
        }
    }
    resolver
}

pub(crate) fn safe_id(id: &str) -> bool {
    (valid_name(id) || is_rumi(id))
        && id != "."
        && !id.contains("..")
        && !id.contains('\\')
        && !id.chars().any(char::is_control)
}

fn directory(data: &Path, id: &str) -> PathBuf {
    data.join("executors").join(id)
}

fn read_manifest(data: &Path, id: &str) -> Result<Option<Manifest>, String> {
    if !safe_id(id) {
        return Ok(None);
    }
    let path = directory(data, id).join("executor.json");
    let Some(text) = read_optional(&path)? else {
        return Ok(None);
    };
    let entry: Manifest = serde_json::from_str(&text)
        .map_err(|error| format!("解析 {} 失败：{error}", path.display()))?;
    if entry.id != id {
        return Err(format!("{} 的 ID 与目录不一致", path.display()));
    }
    Ok(Some(entry))
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("读取 {} 失败：{error}", path.display())),
    }
}

fn manifests(data: &Path) -> Result<BTreeMap<String, Manifest>, String> {
    let mut entries = BTreeMap::new();
    for id in manifest_ids(data)? {
        if let Some(entry) = read_manifest(data, &id)? {
            entries.insert(id, entry);
        }
    }
    Ok(entries)
}

fn manifest_ids(data: &Path) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    let dirs = match fs::read_dir(data.join("executors")) {
        Ok(dirs) => dirs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
        Err(error) => return Err(format!("读取执行器目录失败：{error}")),
    };
    for dir in dirs {
        let dir = dir.map_err(|error| format!("读取执行器目录项失败：{error}"))?;
        if !dir.file_type().map_err(|error| error.to_string())?.is_dir() {
            continue;
        }
        if let Ok(id) = dir.file_name().into_string() {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn logged<T: Default>(data: &Path, value: Result<T, String>) -> T {
    value.unwrap_or_else(|error| {
        crate::log_err(data, &error);
        T::default()
    })
}

pub(crate) fn list_active_names(data: &Path) -> Vec<String> {
    logged(data, manifests(data))
        .into_values()
        .filter(|entry| !entry.archived && valid_name(&entry.id))
        .map(|entry| entry.id)
        .collect()
}

/// 本机执行器摘要（设备入会上报用；按 id 排序）。
pub(crate) fn cards(data: &Path) -> Vec<rumi_core::protocol::ExecutorCard> {
    logged(data, manifests(data))
        .into_values()
        .filter(|entry| safe_id(&entry.id))
        .map(|entry| card_of(data, &entry))
        .collect()
}

pub(crate) fn card(data: &Path, id: &str) -> Option<rumi_core::protocol::ExecutorCard> {
    let entry = logged(data, read_manifest(data, id))?;
    Some(card_of(data, &entry))
}

fn card_of(data: &Path, entry: &Manifest) -> rumi_core::protocol::ExecutorCard {
    rumi_core::protocol::ExecutorCard {
        id: entry.id.clone(),
        display_name: entry.display_name.clone(),
        description: entry.description.clone(),
        usage: entry.usage.clone(),
        rules_scope: entry.rules_scope.clone(),
        session_only: false,
        archived: entry.archived,
        duty: logged(data, duty::load(data, &entry.id)).unwrap_or_default(),
    }
}

pub(crate) fn has_local_turn_manifest(data: &Path, name: &str) -> bool {
    logged(data, read_manifest(data, name)).is_some_and(|entry| entry.local && !entry.archived)
}

pub(crate) fn is_registered_active(data: &Path, name: &str) -> bool {
    logged(data, read_manifest(data, name)).is_some_and(|entry| !entry.archived)
}

pub(crate) fn is_archived_name(data: &Path, name: &str) -> bool {
    logged(data, read_manifest(data, name)).is_some_and(|entry| entry.archived)
}

/// 本次 job 的执行器身份：显式 voice 或本机登记的执行器才算具名执行器；
/// 空 voice 的 job 发给收端客户端本身，收端登录名是席位/设备名，不是执行器身份——
/// 收端跑的是内置 rumi，按设备名判规则范围会把只给 rumi 的 `Rule-` 硬规矩整块滤掉。
pub(crate) fn job_identity(data: &Path, rumi: bool, voice: &str, runner: &str) -> String {
    let id = crate::prompts::duty::executor_name(rumi, voice, runner);
    if rumi
        || !voice.trim().is_empty()
        || is_rumi(&id)
        || id == "rumi-tui"
        || is_registered_active(data, &id)
        || is_archived_name(data, &id)
    {
        id
    } else {
        RUMI.to_string()
    }
}

