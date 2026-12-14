use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::executor::{self, Change, Revision};
use crate::security::perm::{self, Lane, PermissionPolicy};

pub(crate) const NAME: &str = "rumi_executor";
const MANAGE: &str = "rumi_executor/manage";
const DESCRIPTION: &str =
    "管理可接任务的执行器身份、职责和规则范围，不查询在线席位或任务状态。派单用 rumi_task 的 assignee；创建外部实例用 /executor new。";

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
    let id = args.id.as_deref().unwrap_or_default();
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
        "update" | "archive" => {
            if !policy.allow(MANAGE) {
                return Err(format!("工具未获授权: {MANAGE}"));
            }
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
        action => Err(format!("未知 action: {action}；创建实例用 /executor new")),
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
            execute(&data, &read, &json!({"action":"get","id":"rumi"})).unwrap()["id"],
            "rumi"
        );
        assert_eq!(
            execute(
                &data,
                &read,
                &json!({"action":"update","id":"rumi","duty":"read only"})
            ),
            Err(format!("工具未获授权: {MANAGE}"))
        );
        assert!(!data.exists());
    }
}
