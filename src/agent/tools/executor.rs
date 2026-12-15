use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::executor::{self, Change, Process, Revision};
use crate::security::perm::{self, Lane, PermissionPolicy};

pub(crate) const NAME: &str = "rumi_executor";
const MANAGE: &str = "rumi_executor/manage";
const CONFIGURE: &str = "rumi_executor/configure";
const DESCRIPTION: &str =
    "登记、查看、维护执行器。派单用 rumi_task 的 assignee；进程操作名作为任务正文。配置或测试运行方式用主人私信的 !rumi executor。";

pub struct Executor;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
    id: Option<String>,
    duty: Option<String>,
    rules_scope: Option<String>,
    display_name: Option<String>,
    description: Option<String>,
    process: Option<Process>,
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
                "action":{"type":"string","enum":["list","get","create","update","archive"]},
                "id":{"type":"string","description":"执行器 ID；除 list 外必填"},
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
        execute(&data, &perm::load(Some(&data), Lane::Task), args, false)
    }
}

pub(crate) fn definition() -> Value {
    json!({"name":NAME,"description":DESCRIPTION,"parameters":Executor.parameters()})
}

pub(super) fn call_session(args: &Value) -> Result<Value, String> {
    let data = crate::data_dir_or_default();
    execute(&data, &perm::load(Some(&data), Lane::Session), args, false)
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

pub(crate) const SESSION_USAGE: &str =
    "executor list [--all] | executor get/test ID | executor '{\"action\":\"create|configure|update|archive|run\",...}'";

pub(crate) fn session_args(input: &str) -> Result<Value, String> {
    let input = input.trim();
    if input.starts_with('{') {
        return serde_json::from_str(input).map_err(|error| format!("执行器参数无效：{error}"));
    }
    match input.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["list"] => Ok(json!({"action":"list"})),
        ["list", "--all"] => Ok(json!({"action":"list","include_archived":true})),
        [action @ ("get" | "test"), id] => Ok(json!({"action":action,"id":id})),
        _ => Err(SESSION_USAGE.into()),
    }
}

pub(crate) async fn owner_session(
    data: &Path,
    mut args: Value,
    asker: &str,
) -> Result<Value, String> {
    let policy = perm::load(Some(data), Lane::Session);
    if args["action"] == "run" {
        require(&policy, NAME)?;
        require(&policy, "rumi_task")?;
        let payload = args.as_object_mut().ok_or("run 需要 JSON 对象")?;
        let id = payload
            .remove("id")
            .and_then(|value| value.as_str().map(|id| id.trim().to_owned()))
            .ok_or("run 需要执行器 id")?;
        let (_, process) =
            executor::local_process(data, &id)?.ok_or("run 需要已登记的 process 执行器")?;
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .ok_or("run 需要操作名 text")?;
        process.operation(text)?;
        payload.insert("action".into(), json!("create"));
        payload.insert("assignee".into(), json!(id));
        payload.insert("to".into(), json!(id));
        payload.insert("from".into(), json!(asker));
        return super::task::execute_async(data, &args, None).await;
    }
    if args["action"] == "test" {
        require(&policy, NAME)?;
        require(&policy, CONFIGURE)?;
        let args = parse(&args)?;
        return executor::test_runtime(data, args.id.as_deref().unwrap_or_default()).await;
    }
    execute(data, &policy, &args, true)
}

fn require(policy: &dyn PermissionPolicy, name: &str) -> Result<(), String> {
    if !policy.allow(name) {
        return Err(format!("工具未获授权: {name}"));
    }
    Ok(())
}

fn parse(args: &Value) -> Result<Args, String> {
    serde_json::from_value(args.clone()).map_err(|error| format!("{NAME} 参数无效：{error}"))
}

fn execute(
    data: &Path,
    policy: &dyn PermissionPolicy,
    args: &Value,
    owner: bool,
) -> Result<Value, String> {
    require(policy, NAME)?;
    let args = parse(args)?;
    if args.process.is_some() && (!owner || !matches!(args.action.as_str(), "create" | "configure"))
    {
        return Err("进程配置只接受主人的 create 或 configure".into());
    }
    let id = args.id.as_deref().unwrap_or_default();
    let manage = || {
        if owner && policy.allow(CONFIGURE) {
            Ok(())
        } else {
            require(policy, MANAGE)
        }
    };
    match args.action.as_str() {
        "list" => {
            let rows = executor::identities(data, args.include_archived)?;
            Ok(json!({"count":rows.len(),"items":rows}))
        }
        "get" => {
            let (identity, duty) = executor::identity_with_duty(data, id)?;
            let mut row = json!(identity);
            row["duty"] = json!(duty);
            Ok(row)
        }
        "create" => {
            manage()?;
            if args.duty.is_some()
                || args.rules_scope.is_some()
                || args.display_name.is_some()
                || args.description.is_some()
            {
                return Err("create 只登记身份和运行方式；用 update 设置职责和显示信息".into());
            }
            if args.process.is_some() {
                require(policy, CONFIGURE)?;
            }
            Ok(json!(executor::create_identity(data, id, args.process)?))
        }
        "configure" if owner => {
            require(policy, CONFIGURE)?;
            let process = args.process.ok_or("configure 需要 process")?;
            Ok(json!(executor::change_identity(
                data,
                id,
                Change::Process(process)
            )?))
        }
        "update" | "archive" => {
            manage()?;
            let change = if args.action == "archive" {
                Change::Archive
            } else {
                Change::Update(Revision {
                    duty: args.duty,
                    rules_scope: args.rules_scope,
                    display_name: args.display_name,
                    description: args.description,
                })
            };
            Ok(json!(executor::change_identity(data, id, change)?))
        }
        action => Err(format!("未知或未授权的执行器 action: {action}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::perm::Policy;

    #[test]
    fn identity_read_does_not_grant_management() {
        let data = std::env::temp_dir().join(format!(
            "rumi-executor-permission-{}",
            rumi_core::protocol::nid()
        ));
        let read = Policy::AllowList {
            patterns: vec![NAME.into()],
        };
        assert_eq!(
            execute(&data, &read, &json!({"action":"get","id":"rumi"}), false).unwrap()["id"],
            "rumi"
        );
        assert_eq!(
            execute(
                &data,
                &read,
                &json!({"action":"update","id":"rumi","duty":"read only"}),
                false
            ),
            Err(format!("工具未获授权: {MANAGE}"))
        );
        assert!(!data.exists());
    }
}
