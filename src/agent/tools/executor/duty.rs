use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use rumi_core::protocol::{is_rumi, RUMI};

use super::{directory, manifest, read_manifest, read_optional, safe_id};
use crate::prompts::duty::{self, EMBEDDED_RUMI_DUTY};

fn normalized(id: &str) -> &str {
    if id == "rumi-tui" || is_rumi(id) {
        RUMI
    } else {
        id
    }
}

fn path(data: &Path, id: &str) -> Result<PathBuf, String> {
    let dir = directory(data, id);
    let current = read_manifest(data, id)?;
    let rel = current.as_ref().and_then(|entry| entry.extra.get("duty"));
    let Some(rel) = rel else {
        return Ok(dir.join("duty.md"));
    };
    let rel = rel
        .as_str()
        .map(Path::new)
        .filter(|path| {
            !path.as_os_str().is_empty()
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
        .ok_or_else(|| format!("执行器 {id} 的 duty 须使用实例目录内的相对路径"))?;
    let target = dir.join(rel);
    if let Ok(actual) = target.canonicalize() {
        let canonical = dir.canonicalize().map_err(|error| error.to_string())?;
        if !actual.starts_with(canonical) {
            return Err(format!("执行器 {id} 的 duty 指向实例目录外"));
        }
    }
    Ok(target)
}

pub(super) fn load(data: &Path, id: &str) -> Result<Option<String>, String> {
    let id = normalized(id.trim());
    if !safe_id(id) {
        return Ok(None);
    }
    let primary = path(data, id)?;
    let text = if let Some(text) = read_optional(&primary)? {
        Some(text)
    } else if read_manifest(data, id)?.is_none() {
        read_optional(&data.join("bots").join(id).join("duty.md"))?
    } else {
        None
    };
    Ok(text.filter(|text| !text.trim().is_empty()))
}

pub(super) fn preserve_legacy(data: &Path, id: &str) -> Result<(), String> {
    let id = normalized(id);
    let old = data.join("bots").join(id).join("duty.md");
    if old.is_file() && !path(data, id)?.exists() {
        if let Some(text) = read_optional(&old)? {
            write(data, id, &text)?;
        }
    }
    Ok(())
}

pub(crate) fn read_duty(data: &Path, id: &str) -> Option<String> {
    super::logged(data, load(data, id))
}

pub(super) fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::other(format!("{} 不是普通目录", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path),
        Err(error) => Err(error),
    }
}

pub(super) fn write(data: &Path, id: &str, body: &str) -> Result<(), String> {
    let target = path(data, id)?;
    let ancestors: Vec<_> = target
        .ancestors()
        .take_while(|path| *path != data)
        .collect();
    for path in ancestors.into_iter().skip(1).rev() {
        ensure_directory(path).map_err(|error| format!("创建 {} 失败：{error}", path.display()))?;
    }
    if fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} 不是普通文件，未覆盖", target.display()));
    }
    fs::write(&target, body).map_err(|error| format!("写入 {} 失败：{error}", target.display()))
}

pub(crate) fn sync_duties(data: &Path) {
    if read_duty(data, RUMI).is_some() {
        return;
    }
    #[cfg(unix)]
    if let Some(repo) = repository_root() {
        let dest = directory(data, RUMI);
        let link = dest.join("duty.md");
        let source = repo.join(duty::RUMI_DUTY_PATH);
        if fs::symlink_metadata(&link).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            match ensure_directory(&data.join("executors"))
                .and_then(|()| ensure_directory(&dest))
                .and_then(|()| std::os::unix::fs::symlink(&source, &link))
            {
                Ok(()) => return,
                Err(error) => {
                    crate::log_err(data, &format!("同步 Rumi 职责失败：{error}"));
                }
            }
        }
    }
    if let Err(error) = write(data, RUMI, EMBEDDED_RUMI_DUTY) {
        crate::log_err(data, &format!("初始化 Rumi 职责失败：{error}"));
    }
}

#[cfg(unix)]
fn repository_root() -> Option<PathBuf> {
    let has_duty = |repo: &PathBuf| {
        repo.join(duty::RUMI_DUTY_PATH).is_file()
            && fs::read_to_string(repo.join("Cargo.toml"))
                .is_ok_and(|manifest| manifest.lines().any(|line| line == "name = \"rumi\""))
    };
    crate::client::device::primary_repo(Path::new(env!("CARGO_MANIFEST_DIR")))
        .ok()
        .filter(has_duty)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .as_deref()
                .map(crate::client::device::resolved_update_repo)
                .filter(has_duty)
        })
}

pub(crate) fn attach_duty<'a>(duty: &str, prompt: &'a str) -> Cow<'a, str> {
    duty::attach_duty(duty, prompt)
}

pub(crate) fn prompt_for(data: &Path, id: &str) -> (String, String) {
    let scope = super::logged(data, rules_scope(data, id));
    duty::prompt_for(id, scope, read_duty(data, id))
}

pub(crate) fn executor_prompt(
    data: &Path,
    rumi: bool,
    voice: &str,
    runner: &str,
) -> Result<(String, String), String> {
    let id = duty::executor_name(rumi, voice, runner);
    Ok(duty::prompt_for(
        &id,
        rules_scope(data, &id)?,
        load(data, &id)?,
    ))
}

fn rules_scope(data: &Path, id: &str) -> Result<String, String> {
    Ok(manifest(data, normalized(id))?
        .filter(|entry| !entry.archived)
        .map_or_else(String::new, |entry| entry.rules_scope))
}
