//! Executor identity and configuration. The Hub owns dispatch and runtime placement.

mod duty;
mod process;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rumi_core::protocol::{is_rumi, valid_name, RUMI};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::presentation::links::{LinkResolver, LinkRule};

pub(crate) use duty::{executor_prompt, prompt_for, sync_duties};
pub(crate) use process::Process;

#[cfg(test)]
pub(crate) const HEADLESS_TRANSPORT_ARGS: [&str; 2] = ["--headless", "--stdio"];

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum HeadlessCommand {
    Program(PathBuf),
    Argv(Vec<String>),
}

impl HeadlessCommand {
    fn parts(&self, name: &str) -> Result<(&Path, Option<&[String]>), String> {
        let (bin, args) = match self {
            Self::Program(bin) => (bin.as_path(), None),
            Self::Argv(argv) => {
                let (bin, args) = argv
                    .split_first()
                    .ok_or_else(|| format!("执行器 {name} 的 command 数组不能为空"))?;
                if args.iter().any(|arg| arg.contains('\0')) {
                    return Err(format!("执行器 {name} 的 command 参数不能含 NUL"));
                }
                (Path::new(bin), Some(args))
            }
        };
        validate_command(name, bin)?;
        Ok((bin, args))
    }
}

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
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<HeadlessCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inherit_mcp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<Process>,
    /// 探活命令 argv（[程序, 参数...]），任何后端都可用；test 优先执行它。
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    actions: BTreeMap<String, ExecutorAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_only: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    link_rules: Vec<LinkRule>,
    local: bool,
    archived: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutorAction {
    pub(crate) description: String,
    pub(crate) command: Vec<String>,
}

impl Manifest {
    fn is_session_only(&self) -> bool {
        self.session_only.unwrap_or(false)
    }

    fn inherits_mcp(&self) -> bool {
        self.inherit_mcp
            .unwrap_or(matches!(self.command, Some(HeadlessCommand::Program(_))))
    }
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

pub(crate) fn local_process(data: &Path, id: &str) -> Result<Option<(PathBuf, Process)>, String> {
    let Some(entry) = read_manifest(data, id)?.filter(|entry| !entry.archived && !entry.local)
    else {
        return Ok(None);
    };
    let Some(process) = entry.process else {
        return Ok(None);
    };
    if entry.command.is_some() || entry.extra.contains_key("adapter") {
        return Err(format!("执行器 {id} 同时配置了多个执行方式"));
    }
    process.validate()?;
    let dir = directory(data, id);
    if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return Err(format!("执行器 {id} 目录不是普通目录"));
    }
    Ok(Some((dir, process)))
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
        session_only: entry.is_session_only(),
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

pub(crate) struct PythonAdapter {
    pub(crate) directory: PathBuf,
    pub(crate) script: PathBuf,
    pub(crate) runtime: PathBuf,
    pub(crate) env_files: BTreeMap<String, PathBuf>,
}

pub(crate) fn python_adapter(data: &Path, id: &str) -> Result<Option<PythonAdapter>, String> {
    let Some(entry) = read_manifest(data, id)?.filter(|entry| !entry.archived && !entry.local)
    else {
        return Ok(None);
    };
    resolve_python_adapter(data, &entry).map(Some)
}

fn resolve_python_adapter(data: &Path, entry: &Manifest) -> Result<PythonAdapter, String> {
    let id = &entry.id;
    let script = entry
        .extra
        .get("adapter")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("执行器 {id} 未配置 adapter，任务未执行"))?;
    let directory = directory(data, id)
        .canonicalize()
        .map_err(|error| format!("读取执行器 {id} 的实例目录失败：{error}"))?;
    let resolve = |value: &str| {
        let value = Path::new(value);
        if !value
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Err(format!("执行器 {id} 的配置须使用实例目录内的相对文件"));
        }
        directory
            .join(value)
            .canonicalize()
            .ok()
            .filter(|file| file.starts_with(&directory) && file.is_file())
            .ok_or_else(|| format!("执行器 {id} 的实例文件缺失或指向目录外"))
    };
    let script = resolve(script)?;
    let mut env_files = BTreeMap::new();
    if let Some(files) = entry.extra.get("env_files") {
        let files = files
            .as_object()
            .ok_or_else(|| format!("执行器 {id} 的 env_files 须为对象"))?;
        for (key, file) in files {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(format!("执行器 {id} 的 env_files 键无效"));
            }
            let file = file
                .as_str()
                .ok_or_else(|| format!("执行器 {id} 的 env_files 须指定文件路径"))?;
            env_files.insert(key.clone(), resolve(file)?);
        }
    }
    let runtime = data
        .join("executors/_runner/executor.py")
        .canonicalize()
        .ok()
        .filter(|file| file.is_file())
        .ok_or("未安装通用 Python 执行端 executors/_runner/executor.py，任务未执行")?;
    Ok(PythonAdapter {
        directory,
        script,
        runtime,
        env_files,
    })
}

#[derive(Debug, PartialEq)]
pub(crate) struct ExecutorCommand {
    pub(crate) bin: PathBuf,
    pub(crate) args: Option<Vec<String>>,
    pub(crate) inherit_mcp: bool,
    /// 清单里原样透传给执行器会话的参数，内核不解释内容。
    pub(crate) session_options: Option<Value>,
}

pub(crate) fn execution_command(
    data: &Path,
    name: &str,
) -> Result<Option<ExecutorCommand>, String> {
    let Some(entry) =
        read_manifest(data, name.trim())?.filter(|entry| entry.local && !entry.archived)
    else {
        return Ok(None);
    };
    let Some(command) = &entry.command else {
        return Ok(None);
    };
    let (bin, args) = command.parts(name)?;
    let session_options = match entry.extra.get("session_options") {
        None => None,
        Some(Value::Object(fields)) => Some(Value::Object(fields.clone())),
        Some(_) => return Err(format!("执行器 {name} 的 session_options 须为对象")),
    };
    Ok(Some(ExecutorCommand {
        bin: bin.to_path_buf(),
        args: args.map(<[String]>::to_vec),
        inherit_mcp: entry.inherits_mcp(),
        session_options,
    }))
}

fn validate_command(name: &str, bin: &Path) -> Result<(), String> {
    let text = bin.as_os_str().to_string_lossy();
    if text.is_empty()
        || text.chars().any(char::is_control)
        || (!bin.is_absolute()
            && (bin.file_name() != Some(bin.as_os_str()) || text.chars().any(char::is_whitespace)))
    {
        return Err(format!(
            "执行器 {name} 的 command 程序须为 PATH 裸名或绝对路径；参数请用数组单独填写"
        ));
    }
    Ok(())
}

#[cfg(test)]
fn resolve_program(bin: &Path) -> Option<PathBuf> {
    if bin.is_absolute() {
        return crate::process_util::is_executable_file(bin).then(|| bin.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(bin))
            .find(|path| crate::process_util::is_executable_file(path))
    })
}
