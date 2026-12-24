//! Executor identity and configuration. The Hub owns dispatch and runtime placement.

pub(crate) mod configuration;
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

#[derive(Serialize)]
pub(crate) struct Identity {
    id: String,
    display_name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<String>,
    rules_scope: String,
    local: bool,
    archived: bool,
    session_only: bool,
    backend: &'static str,
    operations: Vec<String>,
}

impl From<Manifest> for Identity {
    fn from(entry: Manifest) -> Self {
        let usage = usage_hint(&entry.usage);
        let session_only = entry.is_session_only();
        let backend = if session_only {
            "session"
        } else if entry.local {
            if entry.command.is_some() {
                "headless"
            } else {
                "turn"
            }
        } else if entry.process.is_some() {
            "process"
        } else if entry.extra.contains_key("adapter") {
            "adapter"
        } else {
            "external"
        };
        Self {
            id: entry.id,
            display_name: entry.display_name,
            description: entry.description,
            usage,
            rules_scope: entry.rules_scope,
            local: entry.local,
            archived: entry.archived,
            session_only,
            backend,
            operations: entry
                .process
                .as_ref()
                .map(Process::names)
                .unwrap_or_default(),
        }
    }
}

pub(crate) struct Revision {
    pub(crate) duty: Option<String>,
    pub(crate) rules_scope: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) description: Option<String>,
    /// Some([]) 清除已登记的 version 探活命令。
    pub(crate) version: Option<Vec<String>>,
}

pub(crate) enum Change {
    Update(Revision),
    Process(Process),
    Archive,
}

fn builtin() -> Manifest {
    Manifest {
        id: RUMI.into(),
        local: true,
        ..Default::default()
    }
}

pub(crate) fn identities(data: &Path, include_archived: bool) -> Result<Vec<Identity>, String> {
    let mut entries = manifests(data)?;
    entries.entry(RUMI.into()).or_insert_with(builtin);
    Ok(entries
        .into_values()
        .filter(|entry| include_archived || !entry.archived)
        .map(Identity::from)
        .collect())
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

fn managed_manifest(data: &Path, id: &str) -> Result<Manifest, String> {
    let id = id.trim();
    if !safe_id(id) {
        return Err("需要有效的执行器 ID".into());
    }
    let id = if is_rumi(id) { RUMI } else { id };
    match read_manifest(data, id)? {
        Some(entry) => Ok(entry),
        None if id == RUMI => Ok(builtin()),
        None => Err(format!("执行器不存在：{id}")),
    }
}

pub(crate) fn identity_with_duty(
    data: &Path,
    id: &str,
) -> Result<(Identity, Option<String>), String> {
    let entry = managed_manifest(data, id)?;
    let duty = duty::load(data, &entry.id)?;
    Ok((entry.into(), duty))
}

fn usage_hint(usage: &str) -> Option<String> {
    let usage = usage.trim();
    (!usage.is_empty()).then(|| crate::clip_head(usage, 1_000))
}

pub(crate) fn executor_actions(
    data: &Path,
    id: &str,
) -> Result<BTreeMap<String, ExecutorAction>, String> {
    use crate::security::perm::{self, Lane};

    let Some(entry) = read_manifest(data, id)?.filter(|entry| !entry.archived) else {
        return Ok(BTreeMap::new());
    };
    let policy = perm::load(Some(data), Lane::Session);
    let mut allowed = BTreeMap::new();
    for (name, action) in entry.actions {
        let permission = format!("executor_action/{id}/{name}");
        if !safe_id(&name) || !policy.explicitly_allows(&permission) {
            continue;
        }
        let bin = action.command.first().ok_or("执行器动作缺少程序")?;
        if !Path::new(bin).is_absolute() || action.command.iter().any(|arg| arg.contains('\0')) {
            return Err("执行器动作须使用有效的绝对程序路径".into());
        }
        validate_command(id, Path::new(bin))?;
        allowed.insert(name, action);
    }
    Ok(allowed)
}

pub(crate) fn change_identity(data: &Path, id: &str, change: Change) -> Result<Identity, String> {
    let mut entry = managed_manifest(data, id)?;
    let new_duty = match change {
        Change::Archive => {
            if entry.id == RUMI {
                return Err("不能归档 Rumi 内置执行器".into());
            }
            entry.archived = true;
            None
        }
        Change::Process(process) => {
            set_process(&mut entry, process)?;
            None
        }
        Change::Update(revision) => {
            if let Some(value) = revision.display_name {
                entry.display_name = short(value, 40, "display_name")?;
            }
            if let Some(value) = revision.description {
                entry.description = short(value, 200, "description")?;
            }
            if let Some(value) = revision.rules_scope {
                let value = value.trim().to_ascii_lowercase();
                if value.chars().any(char::is_whitespace) {
                    return Err("rules_scope 不能含空白".into());
                }
                entry.rules_scope = value;
            }
            if let Some(argv) = revision.version {
                entry.version = if argv.is_empty() {
                    None
                } else {
                    validate_version(&entry.id, &argv)?;
                    Some(argv)
                };
            }
            revision.duty
        }
    };
    if let Some(value) = new_duty {
        if value.trim().is_empty() {
            return Err("duty 不能为空".into());
        }
        duty::write(data, &entry.id, &value)?;
        entry
            .extra
            .entry("duty".into())
            .or_insert_with(|| Value::String("duty.md".into()));
    }
    save(data, &entry)?;
    Ok(entry.into())
}

fn set_process(entry: &mut Manifest, process: Process) -> Result<(), String> {
    if entry.local
        || entry.archived
        || entry.command.is_some()
        || entry.extra.contains_key("adapter")
    {
        return Err("不能覆盖本地回合、归档或 Python 适配器的执行方式".into());
    }
    process.validate()?;
    entry.process = Some(process);
    Ok(())
}

pub(crate) fn create_identity(
    data: &Path,
    id: &str,
    process: Option<Process>,
) -> Result<Identity, String> {
    let id = id.trim();
    if !safe_id(id) || !valid_name(id) || is_rumi(id) {
        return Err("需要有效且非保留的执行器 ID".into());
    }
    let mut entry = Manifest {
        id: id.into(),
        ..Default::default()
    };
    if let Some(process) = process {
        set_process(&mut entry, process)?;
    }
    write_manifest(data, &entry, false)?;
    Ok(entry.into())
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

#[cfg(test)]
pub(crate) async fn test_runtime(data: &Path, id: &str) -> Result<Value, String> {
    let entry = configuration::checked_manifest(data, id)?;
    let id = entry.id.as_str();
    if entry.archived {
        return Err(format!(
            "执行器 {id} 已归档；可用 executor restore {id} 恢复后再测试"
        ));
    }
    if let Some(argv) = &entry.version {
        validate_version(id, argv)?;
        let (bin, args) = argv.split_first().expect("version argv 已校验非空");
        let program = resolve_program(Path::new(bin)).ok_or_else(|| {
            format!("执行器 {id} 的 version 命令不可用：`{bin}` 不存在或不可执行")
        })?;
        let result = process::run_command(&program, &directory(data, id), args).await?;
        return Ok(serde_json::json!({
            "id":id,"check":"version","executed":true,"result":result,
            "note":"仅执行已登记的 version 探活，未执行派单操作"
        }));
    }
    if let Some((dir, process)) = local_process(data, id)? {
        let result = process.probe(&dir).await?;
        return Ok(serde_json::json!({
            "id":id,"check":"probe","executed":true,"result":result,
            "note":"仅验证已登记的探测，未执行派单操作"
        }));
    }
    if entry.local {
        if let Some(command) = &entry.command {
            let (bin, args) = command.parts(id)?;
            if resolve_program(bin).is_none() {
                return Err(format!(
                    "执行器 {id} 的 headless 命令不可用：`{}` 不存在或不可执行；请检查 Hub 运行账户的 PATH 或配置绝对路径",
                    bin.display()
                ));
            }
            let mut transport_argv = vec![bin.to_string_lossy().into_owned()];
            match args {
                Some(args) => transport_argv.extend_from_slice(args),
                None => transport_argv.extend(HEADLESS_TRANSPORT_ARGS.map(str::to_owned)),
            }
            return Ok(serde_json::json!({
                "id":id,"check":"configuration","executed":false,"transport_argv":transport_argv,
                "note":"仅检查命令文件；未启动程序，未验证登录、协议或进程状态"
            }));
        }
    } else if entry.extra.contains_key("adapter") {
        resolve_python_adapter(data, &entry)?;
    } else {
        return Err(format!(
            "执行器 {id} 未配置本机运行方式；用 `rumi executor config {id}` 查看配置。外部席位需另查在线状态"
        ));
    }
    Ok(serde_json::json!({
        "id":id,"check":"configuration","executed":false,"note":"只验证本机配置，未验证实际可用性"
    }))
}

fn short(value: String, max: usize, field: &str) -> Result<String, String> {
    let value = value.trim();
    if value.chars().count() > max {
        return Err(format!("{field} 超过 {max} 字；可复用知识请写笔记"));
    }
    Ok(value.into())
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

fn save(data: &Path, entry: &Manifest) -> Result<(), String> {
    write_manifest(data, entry, true)
}

fn write_manifest(data: &Path, entry: &Manifest, replace: bool) -> Result<(), String> {
    use std::io::Write;
    let directory = directory(data, &entry.id);
    duty::ensure_directory(&data.join("executors")).map_err(|error| error.to_string())?;
    duty::ensure_directory(&directory).map_err(|error| error.to_string())?;
    let path = directory.join("executor.json");
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} 不是普通文件，未覆盖", path.display()));
    }
    let tmp = directory.join(format!(".executor-{}.tmp", rumi_core::protocol::nid()));
    let bytes = serde_json::to_vec_pretty(entry).map_err(|error| error.to_string())?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("创建 {} 失败：{error}", tmp.display()))?;
    let result = file.write_all(&bytes).and_then(|()| {
        drop(file);
        if replace {
            fs::rename(&tmp, &path)
        } else {
            fs::hard_link(&tmp, &path)
        }
    });
    if !replace || result.is_err() {
        if let Err(error) = fs::remove_file(tmp) {
            crate::log_err(data, &format!("清理临时执行器清单失败：{error}"));
        }
    }
    if let Err(error) = result {
        return Err(format!("更新 {} 失败：{error}", path.display()));
    }
    Ok(())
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

fn validate_version(name: &str, argv: &[String]) -> Result<(), String> {
    let (bin, args) = argv
        .split_first()
        .ok_or_else(|| format!("执行器 {name} 的 version 须为 [程序, 参数...]"))?;
    if argv.len() > 32
        || args
            .iter()
            .any(|arg| arg.len() > 2048 || arg.contains('\0'))
    {
        return Err(format!("执行器 {name} 的 version 参数过长或含 NUL"));
    }
    validate_command(name, Path::new(bin))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_actions_are_authorized_by_exact_executor_action_permissions() {
        let data = std::env::temp_dir()
            .join(format!("rumi-executor-actions-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(&directory(&data, "worker")).unwrap();
        let manifest = directory(&data, "worker").join("executor.json");
        let command = vec!["/usr/bin/true"];
        fs::write(
            &manifest,
            json!({
                "id":"worker",
                "actions":{"notify":{"description":"Notify","command":command.clone()}}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            data.join("rumi.config.json"),
            r#"{"permissions":{"allow":["executor_action/worker/notify"]}}"#,
        )
        .unwrap();
        assert_eq!(
            executor_actions(&data, "worker").unwrap()["notify"].command,
            command
        );
        assert!(!read_manifest(&data, "worker")
            .unwrap()
            .unwrap()
            .is_session_only());

        fs::remove_dir_all(data).unwrap();
    }
    use serde_json::json;

    #[test]
    fn task_guard_honors_explicit_session_only_mode() {
        let data =
            std::env::temp_dir().join(format!("rumi-executor-mode-{}", rumi_core::protocol::nid()));
        for (id, session_only, expected_backend) in [
            ("standard", None, "headless"),
            ("mixed", Some(false), "headless"),
            ("session-only", Some(true), "session"),
        ] {
            let mut manifest = json!({"id": id, "local": true, "command": ["fixture"]});
            if let Some(value) = session_only {
                manifest["session_only"] = json!(value);
            }
            let dir = directory(&data, id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("executor.json"), manifest.to_string()).unwrap();

            let row = Identity::from(read_manifest(&data, id).unwrap().unwrap());
            assert_eq!(row.backend, expected_backend, "{id}");
            assert_eq!(
                card(&data, id).is_some_and(|entry| entry.session_only),
                expected_backend == "session"
            );
        }
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn list_uses_registered_identity_without_connection_state() {
        let data =
            std::env::temp_dir().join(format!("rumi-identities-{}", rumi_core::protocol::nid()));
        let usage = "只查已授权的会话，不提交变更。";
        for id in ["offline", "connected"] {
            let dir = directory(&data, id);
            fs::create_dir_all(&dir).unwrap();
            let mut manifest = json!({"id":id,"adapter":"adapter.py"});
            if id == "connected" {
                manifest["usage"] = json!(usage);
            }
            fs::write(dir.join("executor.json"), manifest.to_string()).unwrap();
        }
        let rows = identities(&data, false).unwrap();
        for id in ["connected", "offline"] {
            let row = serde_json::to_value(rows.iter().find(|row| row.id == id).unwrap()).unwrap();
            assert!(row.get("online").is_none());
            assert_eq!(row["local"], false);
            assert_eq!(
                row.get("usage").and_then(Value::as_str),
                (id == "connected").then_some(usage)
            );
        }
        change_identity(
            &data,
            "connected",
            Change::Update(Revision {
                duty: Some("read only".into()),
                rules_scope: Some("connected".into()),
                display_name: None,
                description: None,
                version: None,
            }),
        )
        .unwrap();
        assert_eq!(
            prompt_for(&data, "connected"),
            ("read only".into(), "connected".into())
        );
        let (identity, _) = identity_with_duty(&data, "connected").unwrap();
        assert_eq!(serde_json::to_value(identity).unwrap()["usage"], usage);
        assert_eq!(card(&data, "connected").unwrap().usage, usage);
        assert_eq!(
            fs::read_to_string(directory(&data, "connected").join("executor.json"))
                .unwrap()
                .parse::<Value>()
                .unwrap()["adapter"],
            "adapter.py"
        );
        assert!(!has_local_turn_manifest(&data, "offline"));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn updating_identity_preserves_runtime_config_until_archived() {
        let data = std::env::temp_dir().join(format!(
            "rumi-identity-archive-{}",
            rumi_core::protocol::nid()
        ));
        let id = "local-worker";
        let dir = directory(&data, id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("executor.json"),
            json!({"id":id,"local":true,"command":"worker-test","inherit_mcp":false}).to_string(),
        )
        .unwrap();
        fs::write(dir.join("duty.md"), "existing duty").unwrap();
        change_identity(
            &data,
            id,
            Change::Update(Revision {
                duty: None,
                rules_scope: Some("after".into()),
                display_name: None,
                description: None,
                version: None,
            }),
        )
        .unwrap();
        assert_eq!(
            prompt_for(&data, id),
            ("existing duty".into(), "after".into())
        );
        assert_eq!(
            execution_command(&data, id).unwrap(),
            Some(ExecutorCommand {
                bin: PathBuf::from("worker-test"),
                args: None,
                inherit_mcp: false,
                session_options: None,
            })
        );
        change_identity(&data, id, Change::Archive).unwrap();
        assert!(is_archived_name(&data, id));
        assert!(!is_registered_active(&data, id));
        assert!(list_active_names(&data).is_empty());
        assert_eq!(execution_command(&data, id).unwrap(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_runs_for_any_backend_and_update_clears_it() {
        let data =
            std::env::temp_dir().join(format!("rumi-version-probe-{}", rumi_core::protocol::nid()));
        for (id, mut manifest) in [
            (
                "headless-worker",
                json!({"id":"headless-worker","local":true,"command":"missing-worker-binary"}),
            ),
            ("turn-worker", json!({"id":"turn-worker","local":true})),
            (
                "external-worker",
                json!({"id":"external-worker","adapter":"adapter.py"}),
            ),
        ] {
            manifest["version"] = json!(["/bin/echo", "worker 1.2.3"]);
            let dir = directory(&data, id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("executor.json"), manifest.to_string()).unwrap();
            let probe = test_runtime(&data, id).await.unwrap();
            assert_eq!(probe["check"], "version", "{id}");
            assert_eq!(probe["executed"], true, "{id}");
            assert_eq!(probe["result"], "worker 1.2.3", "{id}");
        }
        let id = "turn-worker";
        change_identity(
            &data,
            id,
            Change::Update(Revision {
                duty: None,
                rules_scope: None,
                display_name: None,
                description: None,
                version: Some(vec!["/bin/echo".into(), "2.0".into()]),
            }),
        )
        .unwrap();
        assert_eq!(test_runtime(&data, id).await.unwrap()["result"], "2.0");
        for invalid in [
            vec!["/bin/echo".into(), "bad\0arg".to_owned()],
            vec!["bad name".into()],
            vec!["relative/path".into()],
        ] {
            assert!(change_identity(
                &data,
                id,
                Change::Update(Revision {
                    duty: None,
                    rules_scope: None,
                    display_name: None,
                    description: None,
                    version: Some(invalid),
                }),
            )
            .is_err());
        }
        change_identity(
            &data,
            id,
            Change::Update(Revision {
                duty: None,
                rules_scope: None,
                display_name: None,
                description: None,
                version: Some(vec![]),
            }),
        )
        .unwrap();
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(directory(&data, id).join("executor.json")).unwrap(),
        )
        .unwrap();
        assert!(stored.get("version").is_none());
        let probe = test_runtime(&data, id).await.unwrap();
        assert_eq!(probe["check"], "configuration");
        assert_eq!(probe["executed"], false);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn session_options_pass_through_verbatim() {
        let data = std::env::temp_dir().join(format!(
            "rumi-session-options-{}",
            rumi_core::protocol::nid()
        ));
        let id = "local-worker";
        let dir = directory(&data, id);
        fs::create_dir_all(&dir).unwrap();
        let options = json!({"model":"vendor/model-x","nested":{"list":[1,true]}});
        fs::write(
            dir.join("executor.json"),
            json!({"id":id,"local":true,"command":"worker-test","session_options":options})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            execution_command(&data, id).unwrap().unwrap().session_options,
            Some(options)
        );
        fs::write(
            dir.join("executor.json"),
            json!({"id":id,"local":true,"command":"worker-test","session_options":"model-x"})
                .to_string(),
        )
        .unwrap();
        assert!(execution_command(&data, id)
            .unwrap_err()
            .contains("session_options"));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn link_rules_load_from_existing_manifests_in_declaration_order() {
        use crate::presentation::{links::LinkKind, markdown::DisplayMarkdown};
        use pulldown_cmark::{Event, Tag};
        use std::time::{Duration, UNIX_EPOCH};

        let data =
            std::env::temp_dir().join(format!("rumi-link-rules-{}", rumi_core::protocol::nid()));
        let write_manifest = |id: &str, seconds, rules: &[&str]| {
            let path = directory(&data, id);
            fs::create_dir_all(&path).unwrap();
            let file = path.join("executor.json");
            fs::write(
                &file,
                format!(
                    r#"{{"id":"{id}","archived":true,"link_rules":[{}]}}"#,
                    rules.join(",")
                ),
            )
            .unwrap();
            fs::File::open(file)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };
        let rule =
            r#"{"match":"regex","pattern":"SES_(\\d+)","url_template":"https://tracker.example.test/session/$1"}"#;
        write_manifest(
            "aaa",
            2,
            &[
                r#"{"match":"prefix","pattern":"SES_","url_template":"https://example.test/$1"}"#,
                rule,
                r#"{"match":"regex","pattern":"SES_(\\d+)","url_template":"javascript:$1"}"#,
            ],
        );
        write_manifest(
            "zzz",
            1,
            &[r#"{"match":"regex","pattern":"SES_(\\d+)","url_template":"https://older.example.test/session/$1"}"#],
        );
        let resolver = load_link_resolver(&data);
        write_manifest("aaa", 3, &[]);
        let log = fs::read_to_string(crate::service_log_path(&data, "error.log")).unwrap();
        fs::remove_dir_all(&data).unwrap();
        assert!(log.contains("aaa 的 link_rules[2]"));

        let markdown = DisplayMarkdown::new("历史：SES_123， [会话](SES_456)");
        let links: Vec<_> = markdown
            .events()
            .filter_map(|event| match event {
                Event::Text(text) => text
                    .find("SES_")
                    .and_then(|at| resolver.rule_at(&text, at))
                    .map(|(_, link)| link),
                Event::Start(Tag::Link { dest_url, .. }) => resolver.dest(&dest_url),
                _ => None,
            })
            .collect();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].kind, LinkKind::Url);
        assert_eq!(links[0].target, "https://tracker.example.test/session/123");
        assert_eq!(links[1].target, "https://tracker.example.test/session/456");
    }
}
