use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{directory, managed_manifest, save, Identity, Manifest, Process};

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Runtime {
    Turn,
    Headless {
        command: PathBuf,
        #[serde(default)]
        inherit_mcp: Option<bool>,
    },
    Python {
        adapter: String,
        env_files: Option<BTreeMap<String, String>>,
    },
    Process {
        process: Process,
    },
    Dws {
        program: PathBuf,
    },
    External,
}

fn confined_directory(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    for component in std::iter::once(None).chain(relative.components().map(Some)) {
        if let Some(component) = component {
            let Component::Normal(name) = component else {
                return Err("只能操作 executors 内的相对路径".into());
            };
            path.push(name);
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("读取目录 {} 失败：{error}", path.display()))?;
        if !metadata.is_dir() {
            return Err(format!("{} 不是普通目录", path.display()));
        }
    }
    Ok(path)
}

pub(crate) fn files(data: &Path, relative: &Path) -> Result<Value, String> {
    let dir = confined_directory(&data.join("executors"), relative)?;
    let entries = fs::read_dir(&dir).map_err(|error| format!("读取执行器目录失败：{error}"))?;
    let mut rows = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("读取执行器目录项失败：{error}"))?;
        let kind = entry
            .file_type()
            .map_err(|error| format!("判断执行器目录项类型失败：{error}"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "执行器目录项名称不是 UTF-8")?;
        let kind = if kind.is_dir() {
            "directory"
        } else if kind.is_file() {
            "file"
        } else if kind.is_symlink() {
            "link"
        } else {
            "other"
        };
        rows.insert(name, kind);
        if rows.len() > 200 {
            return Err("目录超过 200 项；请选择更具体的子目录".into());
        }
    }
    Ok(json!({"path":relative,"entries":rows}))
}

pub(super) fn checked_manifest(data: &Path, id: &str) -> Result<Manifest, String> {
    let id = id.trim();
    if !super::safe_id(id) {
        return Err("需要有效的执行器 ID".into());
    }
    let id = if rumi_core::protocol::is_rumi(id) {
        rumi_core::protocol::RUMI
    } else {
        id
    };
    for path in [data.join("executors"), directory(data, id)] {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(format!("{} 不是普通目录", path.display())),
            Err(error) => return Err(format!("读取 {} 失败：{error}", path.display())),
        }
    }
    let manifest = directory(data, id).join("executor.json");
    match fs::symlink_metadata(&manifest) {
        Ok(meta) if meta.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err(format!("{} 不是普通文件", manifest.display())),
        Err(error) => return Err(format!("读取 {} 失败：{error}", manifest.display())),
    }
    managed_manifest(data, id)
}

pub(crate) fn read(data: &Path, id: &str) -> Result<Value, String> {
    let entry = checked_manifest(data, id)?;
    let runtime = if let Some(process) = entry.process.clone() {
        if super::dws::configured(&entry) {
            Runtime::Dws {
                program: process.program().to_owned(),
            }
        } else {
            Runtime::Process { process }
        }
    } else if let Some(command) = entry.command.clone() {
        Runtime::Headless {
            command,
            inherit_mcp: Some(entry.inherit_mcp.unwrap_or(true)),
        }
    } else if let Some(adapter) = entry.extra.get("adapter") {
        let adapter = adapter
            .as_str()
            .ok_or("adapter 须为相对文件路径")?
            .to_owned();
        let env_files = entry
            .extra
            .get("env_files")
            .map(|files| {
                serde_json::from_value(files.clone())
                    .map_err(|_| "env_files 须为名称到相对路径的映射")
            })
            .transpose()?;
        Runtime::Python { adapter, env_files }
    } else if entry.local {
        Runtime::Turn
    } else {
        Runtime::External
    };
    Ok(json!({"identity":Identity::from(entry),"runtime":runtime}))
}

pub(crate) fn restore(data: &Path, id: &str) -> Result<Identity, String> {
    let mut entry = checked_manifest(data, id)?;
    if entry.archived {
        entry.archived = false;
        save(data, &entry)?;
    }
    Ok(entry.into())
}

pub(crate) fn set(data: &Path, id: &str, runtime: Runtime) -> Result<Value, String> {
    let mut entry = checked_manifest(data, id)?;
    if entry.id == rumi_core::protocol::RUMI
        && !matches!(runtime, Runtime::Turn | Runtime::Headless { .. })
    {
        return Err("Rumi 内置执行器必须保留本机回合后端".into());
    }
    let previous_inherit = if entry.local && entry.command.is_some() {
        entry.inherit_mcp
    } else {
        None
    };
    entry.local = false;
    entry.command = None;
    entry.inherit_mcp = None;
    entry.process = None;
    entry.extra.remove("dws_session");
    let had_adapter = entry.extra.remove("adapter").is_some();
    let env_files_before = entry.extra.remove("env_files");
    match runtime {
        Runtime::Turn => entry.local = true,
        Runtime::Headless {
            command,
            inherit_mcp,
        } => {
            super::validate_command(&entry.id, &command)?;
            entry.local = true;
            entry.command = Some(command);
            entry.inherit_mcp = inherit_mcp.or(previous_inherit);
        }
        Runtime::Python { adapter, env_files } => {
            entry.extra.insert("adapter".into(), json!(adapter));
            match env_files {
                Some(env_files) if !env_files.is_empty() => {
                    entry.extra.insert("env_files".into(), json!(env_files));
                }
                None if had_adapter => {
                    entry
                        .extra
                        .extend(env_files_before.map(|files| ("env_files".into(), files)));
                }
                _ => {}
            }
            super::resolve_python_adapter(data, &entry)?;
        }
        Runtime::Process { process } => {
            process.validate()?;
            entry.process = Some(process);
        }
        Runtime::Dws { program } => {
            if entry.id != "dws" {
                return Err("DWS 后端只用于 dws 执行器".into());
            }
            let process = super::dws::process(program);
            process.validate()?;
            entry.process = Some(process);
            entry.extra.insert("dws_session".into(), json!(true));
        }
        Runtime::External => {}
    }
    save(data, &entry)?;
    read(data, &entry.id)
}
