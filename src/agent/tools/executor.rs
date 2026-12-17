use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::Tool;
use crate::executor::{
    self,
    configuration::{self, Runtime},
    Change, Process, Revision,
};
use crate::security::perm::{self, Lane, PermissionPolicy};

pub(crate) const NAME: &str = "rumi_executor";
const MANAGE: &str = "rumi_executor/manage";
const CONFIGURE: &str = "rumi_executor/configure";
const DESCRIPTION: &str =
    "登记、查看或维护任务执行身份。执行器的业务查询使用其 MCP 工具；明确交办使用 rumi_task 的 assignee。";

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
    runtime: Option<Runtime>,
    version: Option<Vec<String>>,
    path: Option<String>,
    #[serde(default)]
    include_archived: bool,
}

impl Tool for Executor {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> String {
        DESCRIPTION.into()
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
                "version":{"type":"array","items":{"type":"string"},"description":"update：version 探活命令 argv，如 [\"/usr/local/bin/copilot\",\"--version\"]；传 [] 清除"},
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
    super::headless_definition(NAME, DESCRIPTION, Executor.parameters())
}

pub(super) fn call_session(args: &Value) -> Result<Value, String> {
    let data = crate::data_dir_or_default();
    execute(&data, &perm::load(Some(&data), Lane::Session), args, false)
}

/// 点名会话里把执行器写动作的草稿准备交回 Hub；仅主人身份且执行器有登记动作时挂载。
/// 动作授权与提交复核仍由 `executor_action/<id>/<name>` 与两阶段确认把守。
pub(crate) type ActionPrepare = Arc<
    dyn Fn(
            String,
            Map<String, Value>,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

pub(super) fn rig(action_prepare: Option<ActionPrepare>) -> rig_core::tool::DynamicTool {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
    let mut parameters = Executor.parameters();
    if action_prepare.is_some() {
        parameters["properties"]["action"]["enum"]
            .as_array_mut()
            .expect("action enum")
            .push(json!("prepare_action"));
        parameters["properties"]["action_name"] =
            json!({"type":"string","description":"prepare_action：用户明确要求现在执行的已登记写动作名；只准备草稿，需用户回复确认码才执行，确认前不执行"});
        parameters["properties"]["arguments"] =
            json!({"type":"object","description":"prepare_action：按动作说明填写的参数"});
    }
    DynamicTool::new_with_context(
        rig_core::message::ToolName::new(NAME).expect("valid executor tool name"),
        DESCRIPTION,
        parameters,
        move |_, args| {
            let action_prepare = action_prepare.clone();
            Box::pin(async move {
                if args["action"] == "prepare_action" {
                    let Some(prepare) = action_prepare else {
                        return Err(ToolExecutionError::other("当前会话不能准备执行器动作；未执行"));
                    };
                    let action_name = args["action_name"]
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .ok_or_else(|| {
                            ToolExecutionError::other("prepare_action 需要 action_name")
                        })?
                        .to_string();
                    let arguments = args["arguments"].as_object().cloned().unwrap_or_default();
                    return prepare(action_name, arguments)
                        .await
                        .map(ToolOutput::text)
                        .map_err(ToolExecutionError::other);
                }
                call_session(&args)
                    .map(|value| ToolOutput::text(value.to_string()))
                    .map_err(ToolExecutionError::other)
            })
        },
    )
}

pub(crate) const SESSION_USAGE: &str =
    "executor help | executor list [--all] | executor files [PATH] | executor get/config/test/restore ID | executor configure ID <runtime JSON> | executor <action JSON>";

pub(crate) const HEADLESS_HELP: &str = r#"rumi executor configure <ID> '{"kind":"headless","command":["<程序>","--stdio"],"inherit_mcp":false}'
rumi executor config <ID>
rumi executor test <ID>
rumi executor {"action":"update","id":"<ID>","version":["<程序>","--version"]}

command 可填程序名或绝对路径（兼容旧启动参数），也可填 [程序, 参数...]（按 argv 原样传递，不经 shell，默认不注入 MCP）。程序仍须兼容 headless JSON-RPC。version 是任何后端都可登记的探活命令 argv，test 优先执行它并回传输出；传 [] 清除。未登记 version 时 test 仅检查命令文件，不启动程序或验证协议。"#;

pub(crate) fn session_args(input: &str) -> Result<Value, String> {
    let input = input.trim();
    if input.starts_with('{') {
        return serde_json::from_str(input).map_err(|error| format!("执行器参数无效：{error}"));
    }
    if let Some((id, runtime)) = input
        .strip_prefix("configure ")
        .and_then(|args| args.trim_start().split_once(char::is_whitespace))
    {
        let runtime: Value =
            serde_json::from_str(runtime).map_err(|error| format!("运行配置无效：{error}"))?;
        return Ok(json!({"action":"configure","id":id,"runtime":runtime}));
    }
    match input.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] | ["help" | "--help" | "-h"] => Ok(json!({"action":"help"})),
        ["list"] => Ok(json!({"action":"list"})),
        ["list", "--all"] => Ok(json!({"action":"list","include_archived":true})),
        ["files"] => Ok(json!({"action":"files"})),
        ["files", path] => Ok(json!({"action":"files","path":path})),
        [action @ ("get" | "config" | "test" | "restore"), id] => {
            Ok(json!({"action":action,"id":id}))
        }
        _ => Err(format!(
            "执行器命令格式错误：{SESSION_USAGE}\n\n```\n{HEADLESS_HELP}\n```"
        )),
    }
}

pub(crate) async fn owner_session(
    data: &Path,
    args: Value,
) -> Result<Value, String> {
    let policy = perm::load(Some(data), Lane::Session);
    if args["action"] == "test" {
        require(&policy, NAME)?;
        require(&policy, CONFIGURE)?;
        let args = parse(&args)?;
        let id = args
            .id
            .as_deref()
            .ok_or("执行器命令格式错误：rumi executor test ID")?;
        return executor::test_runtime(data, id).await;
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
    if args.runtime.is_some() && (!owner || args.action != "configure") {
        return Err("runtime 只接受主人的 configure".into());
    }
    if args.path.is_some() && args.action != "files" {
        return Err("path 只用于 files".into());
    }
    if args.version.is_some() && args.action != "update" {
        return Err("version 只用于 update".into());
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
        "help" if owner => Ok(json!(format!(
            "**执行器管理**\n\n\
             - `rumi executor list`：查看已登记的执行器\n\
             - `rumi executor config ID`：查看当前运行配置\n\
             - `rumi executor configure ID '<runtime JSON>'`：修改运行配置\n\
             - `rumi executor test ID`：执行已登记的 version/probe 探活，或检查配置\n\n\
             其他操作：`{SESSION_USAGE}`\n\n```text\n{HEADLESS_HELP}\n```"
        ))),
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
        "files" if owner => {
            require(policy, CONFIGURE)?;
            configuration::files(data, Path::new(args.path.as_deref().unwrap_or_default()))
        }
        "config" if owner => {
            require(policy, CONFIGURE)?;
            configuration::read(data, id)
        }
        "restore" if owner => {
            require(policy, CONFIGURE)?;
            Ok(json!(configuration::restore(data, id)?))
        }
        "create" => {
            manage()?;
            if args.duty.is_some()
                || args.rules_scope.is_some()
                || args.display_name.is_some()
                || args.description.is_some()
                || args.version.is_some()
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
            match (args.runtime, args.process) {
                (Some(runtime), None) => configuration::set(data, id, runtime),
                (None, Some(process)) => Ok(json!(executor::change_identity(
                    data,
                    id,
                    Change::Process(process)
                )?)),
                _ => Err("configure 须指定 runtime 或兼容参数 process，不能同时指定".into()),
            }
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
                    version: args.version,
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
            shell: Vec::new(),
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

    #[test]
    fn configuration_round_trip_is_private_and_preserves_unmanaged_fields() {
        let data = std::env::temp_dir().join(format!(
            "rumi-config-session-{}",
            rumi_core::protocol::nid()
        ));
        let dir = data.join("executors/draft");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("executor.json");
        std::fs::write(&manifest, r#"{"id":"draft","archived":true,"duty":"duty.md","private_setting":"fixture-private"}"#).unwrap();
        let policy = Policy::AllowList {
            patterns: vec![NAME.into(), CONFIGURE.into()],
            shell: Vec::new(),
        };
        let args = json!({"action":"configure","id":"draft",
            "runtime":{"kind":"headless","command":"worker","inherit_mcp":false}});
        assert!(execute(&data, &policy, &args, false).is_err());
        assert!(execute(
            &data,
            &policy,
            &json!({"action":"restore","id":"draft"}),
            false
        )
        .is_err());
        let response = execute(&data, &policy, &args, true).unwrap();
        assert_eq!(response["identity"]["archived"], true);
        assert_eq!(response["runtime"], args["runtime"]);
        let config = json!({"action":"config","id":"draft"});
        assert!(execute(&data, &policy, &config, false).is_err());
        assert_eq!(execute(&data, &policy, &config, true).unwrap(), response);
        let changed_command = session_args(
            r#"configure draft {"kind":"headless","command":["/usr/local/bin/worker","--headless","--stdio"]}"#,
        )
        .unwrap();
        let changed = execute(&data, &policy, &changed_command, true).unwrap();
        assert_eq!(
            changed["runtime"]["command"],
            changed_command["runtime"]["command"]
        );
        assert_eq!(changed["runtime"]["inherit_mcp"], false);
        for invalid in [json!([]), json!([""]), json!(["worker", "bad\0arg"])] {
            let args = json!({"action":"configure","id":"draft",
                "runtime":{"kind":"headless","command":invalid}});
            assert!(execute(&data, &policy, &args, true).is_err());
        }
        assert_eq!(execute(&data, &policy, &config, true).unwrap(), changed);
        let version = json!(["/bin/echo", "1.0"]);
        execute(
            &data,
            &policy,
            &json!({"action":"update","id":"draft","version":version}),
            true,
        )
        .unwrap();
        assert_eq!(
            execute(&data, &policy, &config, true).unwrap()["version"],
            version
        );
        let reconfigured = execute(&data, &policy, &args, true).unwrap();
        assert_eq!(reconfigured["version"], version);
        assert!(execute(
            &data,
            &policy,
            &json!({"action":"configure","id":"draft","runtime":{"kind":"turn"},"version":version}),
            true
        )
        .is_err());
        assert!(!response.to_string().contains("fixture-private"));
        let stored: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(stored["private_setting"], "fixture-private");
        assert_eq!(stored["duty"], "duty.md");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inventory_lists_unregistered_folders_without_following_links() {
        let data = std::env::temp_dir().join(format!(
            "rumi-inventory-session-{}",
            rumi_core::protocol::nid()
        ));
        let root = data.join("executors");
        std::fs::create_dir_all(root.join("_runner")).unwrap();
        std::fs::create_dir_all(root.join("assets/scripts")).unwrap();
        std::fs::write(root.join("assets/scripts/setup.py"), "fixture").unwrap();
        std::os::unix::fs::symlink(&data, root.join("escape")).unwrap();
        let policy = Policy::AllowList {
            patterns: vec![NAME.into(), CONFIGURE.into()],
            shell: Vec::new(),
        };
        let inventory = execute(&data, &policy, &json!({"action":"files"}), true).unwrap();
        assert_eq!(
            inventory["entries"],
            json!({"_runner":"directory","assets":"directory","escape":"link"})
        );
        let subdir = execute(
            &data,
            &policy,
            &session_args("files assets/scripts").unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(subdir["entries"], json!({"setup.py":"file"}));
        for path in ["escape", "assets/../..", "/"] {
            assert!(execute(&data, &policy, &json!({"action":"files","path":path}), true).is_err());
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn configuring_python_retains_references_and_rejects_escaping_adapters() {
        let data = std::env::temp_dir().join(format!(
            "rumi-config-adapter-{}",
            rumi_core::protocol::nid()
        ));
        let dir = data.join("executors/draft");
        let runner = data.join("executors/_runner");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&runner).unwrap();
        std::fs::write(runner.join("executor.py"), "").unwrap();
        std::fs::write(dir.join("new.py"), "").unwrap();
        std::fs::write(dir.join("secret.json"), "fixture-content").unwrap();
        let source =
            r#"{"id":"draft","adapter":"old.py","env_files":{"APP_CONFIG":"secret.json"}}"#;
        std::fs::write(dir.join("executor.json"), source).unwrap();
        let policy = Policy::AllowList {
            patterns: vec![NAME.into(), CONFIGURE.into()],
            shell: Vec::new(),
        };
        let change = |path| {
            json!({"action":"configure","id":"draft",
            "runtime":{"kind":"python","adapter":path}})
        };
        let invalid = execute(&data, &policy, &change("../_runner/executor.py"), true);
        assert!(invalid.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("executor.json")).unwrap(),
            source
        );
        let updated = execute(&data, &policy, &change("new.py"), true).unwrap();
        assert_eq!(
            updated["runtime"]["env_files"],
            json!({"APP_CONFIG":"secret.json"})
        );
        assert!(!updated.to_string().contains("fixture-content"));
        assert_eq!(
            executor::python_adapter(&data, "draft")
                .unwrap()
                .unwrap()
                .script,
            dir.join("new.py").canonicalize().unwrap()
        );
        std::fs::remove_dir_all(&data).unwrap();
    }
}
