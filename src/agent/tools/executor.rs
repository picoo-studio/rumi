mod duty;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rumi_core::protocol::{is_rumi, valid_name, RUMI};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::Tool;
use crate::security::perm::{self, Lane, PermissionPolicy};

pub(crate) use duty::{attach_duty, executor_prompt, prompt_for, read_duty, sync_duties};

pub(crate) const NAME: &str = "rumi_executor";
const MANAGE: &str = "rumi_executor/manage";
const DESCRIPTION: &str =
    "查询执行器身份；update 改职责或规则范围，archive 归档。创建外部实例用 /executor new。";

pub struct Executor;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Manifest {
    #[serde(alias = "bot")]
    id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    display_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    rules_scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inherit_mcp: Option<bool>,
    local: bool,
    archived: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
    id: Option<String>,
    duty: Option<String>,
    rules_scope: Option<String>,
    display_name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    include_archived: bool,
}

impl Tool for Executor {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> &'static str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,"required":["action"],
            "properties":{
                "action":{"type":"string","enum":["list","get","update","archive"]},
                "id":{"type":"string","description":"执行器 ID；get、update、archive 必填"},
                "duty":{"type":"string","description":"update：完整职责正文"},
                "rules_scope":{"type":"string"},
                "display_name":{"type":"string"},
                "description":{"type":"string"},
                "include_archived":{"type":"boolean"}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let data = crate::data_dir_or_default();
        execute(&data, &perm::load(Some(&data), Lane::Task), args)
    }
}

pub(crate) fn definition() -> Value {
    json!({"name":NAME,"description":DESCRIPTION,"parameters":Executor.parameters()})
}

pub(super) fn call_session(args: &Value) -> Result<Value, String> {
    let data = crate::data_dir_or_default();
    execute(&data, &perm::load(Some(&data), Lane::Session), args)
}

pub(super) fn rig() -> rig_core::tool::DynamicTool {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
    DynamicTool::new_with_context(
        rig_core::message::ToolName::new(NAME).expect("valid executor tool name"),
        DESCRIPTION,
        Executor.parameters(),
        |_, args| {
            Box::pin(async move {
                call_session(&args)
                    .map(|value| ToolOutput::text(value.to_string()))
                    .map_err(ToolExecutionError::other)
            })
        },
    )
}

fn execute(data: &Path, policy: &dyn PermissionPolicy, args: &Value) -> Result<Value, String> {
    if !policy.allow(NAME) {
        return Err(format!("工具未获授权: {NAME}"));
    }
    let args: Args = serde_json::from_value(args.clone())
        .map_err(|error| format!("{NAME} 参数无效：{error}"))?;
    let mut entries = manifests(data)?;
    entries.entry(RUMI.into()).or_insert_with(|| Manifest {
        id: RUMI.into(),
        local: true,
        ..Default::default()
    });
    let view = |entry: &Manifest| {
        json!({
            "id":entry.id,"display_name":entry.display_name,"description":entry.description,
            "rules_scope":entry.rules_scope,"local":entry.local,"archived":entry.archived
        })
    };
    if args.action == "list" {
        let rows: Vec<_> = entries
            .values()
            .filter(|entry| args.include_archived || !entry.archived)
            .map(view)
            .collect();
        return Ok(json!({"count":rows.len(),"items":rows}));
    }
    if !matches!(args.action.as_str(), "get" | "update" | "archive") {
        return Err(format!(
            "未知 action: {}；创建实例用 /executor new",
            args.action
        ));
    }
    let id = args
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| safe_id(id))
        .ok_or("需要有效的执行器 ID")?;
    let id = if is_rumi(id) { RUMI } else { id };
    let entry = entries
        .get_mut(id)
        .ok_or_else(|| format!("执行器不存在：{id}"))?;
    if args.action == "get" {
        let mut row = view(entry);
        row["duty"] = json!(duty::load(data, id)?);
        return Ok(row);
    }
    if !policy.allow(MANAGE) {
        return Err(format!("工具未获授权: {MANAGE}"));
    }
    let preserve_duty = args.duty.is_none() && read_manifest(data, id)?.is_none();
    if args.action == "archive" {
        if id == RUMI {
            return Err("不能归档 Rumi 内置执行器".into());
        }
        entry.archived = true;
    } else {
        if let Some(value) = args.display_name {
            entry.display_name = short(value, 40, "display_name")?;
        }
        if let Some(value) = args.description {
            entry.description = short(value, 200, "description")?;
        }
        if let Some(value) = args.rules_scope {
            let value = value.trim().to_ascii_lowercase();
            if value.chars().any(char::is_whitespace) {
                return Err("rules_scope 不能含空白".into());
            }
            entry.rules_scope = value;
        }
        if let Some(value) = args.duty {
            if value.trim().is_empty() {
                return Err("duty 不能为空".into());
            }
            duty::write(data, id, &value)?;
            entry.extra.entry("duty".into()).or_insert(json!("duty.md"));
        }
    }
    if preserve_duty {
        duty::preserve_legacy(data, id)?;
    }
    save(data, entry)?;
    Ok(view(entry))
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

fn legacy(data: &Path) -> Result<BTreeMap<String, Manifest>, String> {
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

fn manifest(data: &Path, id: &str) -> Result<Option<Manifest>, String> {
    if !safe_id(id) {
        return Ok(None);
    }
    if let Some(entry) = read_manifest(data, id)? {
        return Ok(Some(entry));
    }
    Ok(legacy(data)?.remove(id))
}

fn manifests(data: &Path) -> Result<BTreeMap<String, Manifest>, String> {
    let mut entries = legacy(data)?;
    let dirs = match fs::read_dir(data.join("executors")) {
        Ok(dirs) => dirs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
        Err(error) => return Err(format!("读取执行器目录失败：{error}")),
    };
    for dir in dirs {
        let dir = dir.map_err(|error| format!("读取执行器目录项失败：{error}"))?;
        if !dir.file_type().map_err(|error| error.to_string())?.is_dir() {
            continue;
        }
        if let Ok(id) = dir.file_name().into_string() {
            if safe_id(&id) {
                if let Some(entry) = read_manifest(data, &id)? {
                    entries.insert(id, entry);
                }
            }
        }
    }
    Ok(entries)
}

fn save(data: &Path, entry: &Manifest) -> Result<(), String> {
    let directory = directory(data, &entry.id);
    duty::ensure_directory(&data.join("executors")).map_err(|error| error.to_string())?;
    duty::ensure_directory(&directory).map_err(|error| error.to_string())?;
    let path = directory.join("executor.json");
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} 不是普通文件，未覆盖", path.display()));
    }
    let tmp = directory.join(format!(".executor-{}.tmp", rumi_core::protocol::nid()));
    let bytes = serde_json::to_vec_pretty(entry).map_err(|error| error.to_string())?;
    fs::write(&tmp, bytes).map_err(|error| format!("写入 {} 失败：{error}", tmp.display()))?;
    if let Err(error) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(tmp);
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

pub(crate) fn is_defined_executor(data: &Path, name: &str) -> bool {
    logged(data, manifest(data, name)).is_some_and(|entry| entry.local && !entry.archived)
}

pub(crate) fn is_registered_active(data: &Path, name: &str) -> bool {
    logged(data, manifest(data, name)).is_some_and(|entry| !entry.archived)
}

pub(crate) fn is_archived_name(data: &Path, name: &str) -> bool {
    logged(data, manifest(data, name)).is_some_and(|entry| entry.archived)
}

pub(crate) struct PythonAdapter {
    pub(crate) directory: PathBuf,
    pub(crate) script: PathBuf,
    pub(crate) runtime: PathBuf,
    pub(crate) env_files: BTreeMap<String, PathBuf>,
}

pub(crate) fn python_adapter(data: &Path, id: &str) -> Result<Option<PythonAdapter>, String> {
    let Some(entry) = manifest(data, id)?.filter(|entry| !entry.archived && !entry.local) else {
        return Ok(None);
    };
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
    Ok(Some(PythonAdapter {
        directory,
        script,
        runtime,
        env_files,
    }))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExecutorCommand {
    pub(crate) bin: PathBuf,
    pub(crate) inherit_mcp: bool,
}

pub(crate) fn execution_command(
    data: &Path,
    name: &str,
) -> Result<Option<ExecutorCommand>, String> {
    let Some(entry) = manifest(data, name.trim())?.filter(|entry| entry.local && !entry.archived)
    else {
        return Ok(None);
    };
    let Some(bin) = entry.command else {
        return Ok(None);
    };
    if !bin.is_absolute() && bin.file_name() != Some(bin.as_os_str()) {
        return Err(format!("执行器 {name} 的 command 须为 PATH 裸名或绝对路径"));
    }
    Ok(Some(ExecutorCommand {
        bin,
        inherit_mcp: entry.inherit_mcp.unwrap_or(true),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::perm::Policy;

    #[test]
    fn list_uses_registered_identity_without_connection_state() {
        let data =
            std::env::temp_dir().join(format!("rumi-identities-{}", rumi_core::protocol::nid()));
        for id in ["offline", "connected"] {
            let dir = directory(&data, id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("executor.json"),
                json!({"id":id,"adapter":"adapter.py"}).to_string(),
            )
            .unwrap();
        }
        let call = |policy: &Policy, args| execute(&data, policy, &args);
        let read = Policy::AllowList {
            patterns: vec![NAME.into()],
        };
        let result = call(&read, json!({"action":"list"})).unwrap();
        let rows = result["items"].as_array().unwrap();
        for id in ["connected", "offline"] {
            let row = rows.iter().find(|row| row["id"] == id).unwrap();
            assert!(row.get("online").is_none());
            assert_eq!(row["local"], false);
        }
        assert!(call(&read, json!({"action":"archive","id":"connected"})).is_err());
        call(&Policy::AllowAll, json!({"action":"update","id":"connected","duty":"read only","rules_scope":"connected"})).unwrap();
        assert_eq!(
            prompt_for(&data, "connected"),
            ("read only".into(), "connected".into())
        );
        assert_eq!(
            fs::read_to_string(directory(&data, "connected").join("executor.json"))
                .unwrap()
                .parse::<Value>()
                .unwrap()["adapter"],
            "adapter.py"
        );
        assert!(!is_defined_executor(&data, "offline"));
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn legacy_identity_is_read_only_until_an_authorized_update() {
        let data = std::env::temp_dir().join(format!(
            "rumi-identity-migrate-{}",
            rumi_core::protocol::nid()
        ));
        let old = data.join("log/bot/bots.json");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        let original = r#"[{"bot":"local-worker","command":"worker-test","rules_scope":"before"}]"#;
        fs::write(&old, original).unwrap();
        let legacy_duty = data.join("bots/local-worker/duty.md");
        fs::create_dir_all(legacy_duty.parent().unwrap()).unwrap();
        fs::write(&legacy_duty, "old duty").unwrap();
        assert!(is_defined_executor(&data, "local-worker"));
        assert_eq!(
            execution_command(&data, "local-worker").unwrap(),
            Some(ExecutorCommand {
                bin: PathBuf::from("worker-test"),
                inherit_mcp: true,
            })
        );
        execute(
            &data,
            &Policy::AllowAll,
            &json!({
                "action":"update","id":"local-worker","rules_scope":"after"
            }),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&old).unwrap(), original);
        fs::remove_file(legacy_duty).unwrap();
        assert_eq!(
            prompt_for(&data, "local-worker"),
            ("old duty".into(), "after".into())
        );
        assert!(is_defined_executor(&data, "local-worker"));
        fs::remove_dir_all(&data).unwrap();
    }
}
