mod tasks;

use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::ledger::task::{self, TaskRecord, TaskStatus};
use crate::prompts::task::task_read as prompt;
use crate::security::perm::{self, Lane, PermissionPolicy, Policy};

pub(crate) use tasks::{paginate, validate_channel, validate_page, ExecutorTask, TaskLookup};

pub(crate) const NAME: &str = "rumi_task";
pub(crate) const DENIED: &str = "任务不存在，或当前会话无权读取";

#[derive(Clone)]
pub(crate) struct Access {
    asker: String,
    room: bool,
    task_lookup: Option<TaskLookup>,
}

impl Access {
    pub(crate) fn for_turn(opts: &crate::agent::llm::Opts) -> Option<Self> {
        if !opts.allow_tools || !matches!(opts.kind, "chat" | "foreground") || opts.asker.is_empty()
        {
            return None;
        }
        let scope = match opts.history_key.as_str() {
            "room" => rumi_core::protocol::Scope::Room,
            key if key.starts_with("dm-") => rumi_core::protocol::Scope::Dm,
            _ => return None,
        };
        Self::for_session(scope, &opts.asker).map(|mut access| {
            access.task_lookup = opts.executor_task_lookup.clone();
            access
        })
    }

    pub(crate) fn for_session(scope: rumi_core::protocol::Scope, asker: &str) -> Option<Self> {
        (!asker.is_empty()).then(|| Self {
            asker: asker.into(),
            room: scope == rumi_core::protocol::Scope::Room,
            task_lookup: None,
        })
    }

    pub(crate) fn for_rpc(asker: &str, room: bool) -> Result<Self, String> {
        let asker = asker.trim();
        if asker.is_empty() {
            return Err("任务读请求缺少 asker".into());
        }
        let scope = if room { rumi_core::protocol::Scope::Room } else { rumi_core::protocol::Scope::Dm };
        Self::for_session(scope, asker).ok_or_else(|| "任务读请求身份无效".into())
    }

    pub(crate) fn asker(&self) -> &str { &self.asker }

    pub(crate) fn room(&self) -> bool { self.room }

    pub(crate) fn can_read(&self, record: &TaskRecord) -> bool {
        !record.deleted
            && if self.room { record.scope == "room" } else { record.scope == "dm" && record.source.from == self.asker }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Tasks {
        channel: Option<String>,
        task_id: Option<String>,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
}

fn first_page() -> u32 { 1 }
fn default_list_size() -> u32 { 20 }

fn parameters() -> Value {
    let mut parameters = super::task::Task.parameters();
    let properties = parameters["properties"].as_object_mut().expect("task properties");
    let enum_values = properties.get_mut("action").and_then(|action| action["enum"].as_array_mut())
        .expect("task actions");
    for action in ["board", "tasks"] {
        if !enum_values.iter().any(|value| value == action) {
            enum_values.push(json!(action));
        }
    }
    let status_enum: Vec<Value> = TaskStatus::all().iter().map(|status| json!(status.as_str())).collect();
    let read = json!({
        "query": {"type":"string", "description":prompt::QUERY},
        "statuses": {"type":"array", "items":{"enum":status_enum}, "description":prompt::STATUSES},
        "delivery": {"type":"string", "enum":["delivered","awaiting","none"], "description":prompt::DELIVERY},
        "completion": {"type":"boolean", "description":prompt::COMPLETION},
        "channel": {"type":"string", "description":prompt::CHANNEL},
        "page": {"type":"integer", "minimum":1},
        "size": {"type":"integer", "minimum":1, "maximum":100}
    });
    properties.extend(read.as_object().expect("read properties").clone());
    parameters
}

pub(crate) fn definition() -> Value {
    super::headless_definition(NAME, prompt::DESCRIPTION, parameters())
}

pub(super) async fn call_if_read(access: &Access, args: &Value) -> Option<Result<Value, String>> {
    let action = args.get("action")?.as_str()?.trim();
    if !["board", "show", "tasks"].iter().any(|read| action.eq_ignore_ascii_case(read)) {
        return None;
    }
    if let Some(data) = crate::data_dir() {
        if let Err(error) = ensure_allowed(&perm::load(Some(&data), Lane::Session)) {
            return Some(Err(error));
        }
    }
    if action.eq_ignore_ascii_case("tasks") && access.task_lookup.is_some() {
        return Some(execute_tasks_lookup(access, args).await);
    }
    Some(super::task::request_read_async(access.clone(), args.clone()).await)
}

pub(crate) async fn execute_tasks_lookup(access: &Access, args: &Value) -> Result<Value, String> {
    let action = Action::deserialize(args).map_err(|error| format!("{NAME} 参数无效：{error}"))?;
    match action {
        Action::Tasks { channel, task_id, page, size } => {
            let task = task_id.as_deref().map(|id| resolve_task_record(Path::new(""), access, id)).transpose()?;
            tasks::list(access.task_lookup.as_ref(), channel, task.as_ref(), page, size)
                .await
                .map(|(tasks, total)| json!({"tasks": tasks, "total": total}))
        }
    }
}

pub(crate) fn ensure_allowed(policy: &Policy) -> Result<(), String> {
    if !policy.allow(NAME) {
        return Err(format!("工具未获授权: {NAME}"));
    }
    Ok(())
}

pub(crate) fn resolve_task_record(data: &Path, access: &Access, task_id: &str) -> Result<TaskRecord, String> {
    let task_id = task_id.trim();
    if task_id.is_empty() {
        return Err("task_id 不能为空".into());
    }
    task::projected_if(data, task_id, || crate::task_ops::resolve_task_alias(data, task_id), |record| {
        access.can_read(record)
    })
    .ok_or_else(|| DENIED.to_string())
}

pub(super) fn rig(access: Access, task_id: Option<String>) -> rig_core::tool::DynamicTool {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};

    DynamicTool::new_with_context(
        rig_core::message::ToolName::new(NAME).expect("valid executor read tool name"),
        prompt::DESCRIPTION,
        parameters(),
        move |_, args| {
            let (access, task_id) = (access.clone(), task_id.clone());
            Box::pin(async move {
                if let Some(result) = call_if_read(&access, &args).await {
                    return result.map(|value| ToolOutput::text(value.to_string()))
                        .map_err(ToolExecutionError::other);
                }
                let reply = super::invoke_builtin_async(NAME, &args, task_id.as_deref(), Lane::Session, None).await;
                if reply.result_type == "failure" {
                    Err(ToolExecutionError::other(reply.text))
                } else {
                    Ok(ToolOutput::text(reply.text))
                }
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 读侧 schema 只广告三态；待决/验收筛选键已随链路删除。
    #[test]
    fn advertised_schema_uses_three_state_statuses_only() {
        let params = parameters();
        let props = &params["properties"];
        assert_eq!(props["statuses"]["items"]["enum"], json!(["todo", "doing", "done"]));
        assert!(props.get("acceptance_state").is_none() && props.get("needs_confirmation").is_none() && props.get("acceptance").is_none());
    }
}
