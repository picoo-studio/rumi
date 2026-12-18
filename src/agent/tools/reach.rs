//! `rumi_reach`：名册、探活、派单、远端命令。
//!
//! 本文件只管参数面与校验，怎么走由 `crate::reach` 决定；人工通道 `rumi channel reach` 共用同一入口。
//! assign 不自己建卡：转交 `rumi_task create`（dispatch 可选、旧 acceptance 并入目标正文，
//! 权限走 permissions.task.allow），派单只有一条建卡路径。

use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::prompts::tools::reach as prompt;

pub(crate) const NAME: &str = "rumi_reach";
const SSH_DEFAULT_SECS: u64 = 60;
const SSH_MAX_SECS: u64 = 600;

pub struct Reach;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    List,
    Probe,
    Assign,
    Ssh,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: Action,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    acceptance: Option<Vec<String>>,
    #[serde(default)]
    dispatch: Option<Value>,
}

/// 校验后的调用。参数面在进线程前定死，缺参不碰 Hub 也不起进程。
#[derive(Debug)]
enum Request {
    List,
    Probe(String),
    /// 已装配好的 `rumi_task create` 入参；验收与派单契约由建卡侧校验。
    Assign(Value),
    Ssh(String, String, Duration),
}

impl Tool for Reach {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> String {
        prompt::DESCRIPTION.into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object","additionalProperties":false,"required":["action"],
            "properties":{
                "action":{"type":"string","enum":["list","probe","assign","ssh"],"description":prompt::ACTION},
                "target":{"type":"string","description":prompt::TARGET},
                "text":{"type":"string","description":prompt::TEXT},
                "command":{"type":"string","description":prompt::COMMAND},
                "timeout_secs":{"type":"integer","description":prompt::TIMEOUT_SECS},
                "acceptance":{"type":"array","items":{"type":"string"},"description":prompt::ACCEPTANCE},
                "dispatch":{"type":"object","description":prompt::DISPATCH}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: Args = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_reach 参数无效：{error}"))?;
        let request = prepare(args)?;
        super::run_async_in_new_thread(
            "rumi_reach 运行时创建失败",
            "rumi_reach 线程异常退出",
            move || async move {
                match request {
                    Request::List => crate::reach::list().await,
                    Request::Probe(target) => crate::reach::probe(&target).await,
                    Request::Assign(args) => super::task::call_async_task(&args, None).await,
                    Request::Ssh(target, command, timeout) => {
                        crate::reach::ssh(&target, &command, timeout)
                    }
                }
            },
        )
    }
}

fn prepare(args: Args) -> Result<Request, String> {
    let target = nonempty(args.target.as_deref());
    match args.action {
        Action::List => Ok(Request::List),
        Action::Probe => Ok(Request::Probe(require_target(target)?)),
        Action::Assign => {
            let mut create = json!({
                "action":"create",
                "assignee":require_target(target)?,
                "text":nonempty(args.text.as_deref())
                    .ok_or("assign 需要 text：要这个目标做什么")?,
            });
            if let Some(acceptance) = args.acceptance {
                create["acceptance"] = json!(acceptance);
            }
            if let Some(dispatch) = args.dispatch {
                create["dispatch"] = dispatch;
            }
            Ok(Request::Assign(create))
        }
        Action::Ssh => {
            let secs = args
                .timeout_secs
                .unwrap_or(SSH_DEFAULT_SECS)
                .clamp(1, SSH_MAX_SECS);
            Ok(Request::Ssh(
                require_target(target)?,
                nonempty(args.command.as_deref())
                    .ok_or("ssh 需要 command：要在目标上执行的命令")?
                    .to_owned(),
                Duration::from_secs(secs),
            ))
        }
    }
}

pub(crate) const SESSION_SSH_DENIAL: &str =
    "会话不提供 rumi_reach ssh：远端执行命令请用 rumi_task create 建卡交给后台执行器";

/// 会话 lane 的 rumi_reach：去掉 ssh 与只给 ssh 用的参数。
pub(crate) fn session_parameters() -> Value {
    let mut schema = Reach.parameters();
    schema["properties"]["action"]["enum"] = json!(["list", "probe", "assign"]);
    schema["properties"]["action"]["description"] =
        json!("list 名册；probe 探活；assign 派单");
    if let Some(properties) = schema["properties"].as_object_mut() {
        properties.remove("command");
        properties.remove("timeout_secs");
    }
    schema
}

pub(crate) fn session_description() -> String {
    "reach：list 列可达目标，probe 探活，assign 派任务。target 取 list 回执里 agents 的 target。会话不提供 ssh；远端执行命令请建卡交给后台执行器。".into()
}

pub(crate) fn is_ssh_call(args: &Value) -> bool {
    args.get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| action.trim().eq_ignore_ascii_case("ssh"))
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn require_target(target: Option<&str>) -> Result<String, String> {
    target
        .map(str::to_owned)
        .ok_or_else(|| "需要 target；先用 list 取精确 target".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(args: Value) -> Result<Request, String> {
        let args: Args = serde_json::from_value(args).unwrap();
        prepare(args)
    }

    #[test]
    fn missing_target_text_and_command_are_rejected_before_any_call() {
        for args in [
            json!({"action":"probe"}),
            json!({"action":"assign","target":"  "}),
            json!({"action":"ssh","target":"a/b/c"}),
        ] {
            assert!(prepared(args.clone()).is_err(), "{args}");
        }
        let error = prepared(json!({"action":"assign","target":"a/b/c"})).unwrap_err();
        assert!(error.contains("text"), "{error}");
        let error = prepared(json!({"action":"ssh","target":"a/b/c","command":"  "})).unwrap_err();
        assert!(error.contains("command"), "{error}");
        assert!(matches!(
            prepared(json!({"action":"list"})),
            Ok(Request::List)
        ));
    }

    #[test]
    fn ssh_timeout_defaults_and_clamps() {
        let timeout = |secs: Option<u64>| {
            let mut args = json!({"action":"ssh","target":"a/b/c","command":"true"});
            if let Some(secs) = secs {
                args["timeout_secs"] = json!(secs);
            }
            match prepared(args).unwrap() {
                Request::Ssh(_, _, timeout) => timeout,
                _ => panic!("不是 ssh"),
            }
        };
        assert_eq!(timeout(None), Duration::from_secs(SSH_DEFAULT_SECS));
        assert_eq!(timeout(Some(0)), Duration::from_secs(1));
        assert_eq!(timeout(Some(9_999)), Duration::from_secs(SSH_MAX_SECS));
    }

    #[test]
    fn assign_is_assembled_as_a_task_create_for_the_target() {
        let request = prepared(json!({
            "action":"assign",
            "target":"tester/mac/tester",
            "text":"整理文件",
            "acceptance":["reports/orders.csv 首行是 id,name"],
            "dispatch":{
                "input":{"reference":"fixtures/orders.csv","version":"v2"},
                "output":{"reference":"reports/orders.csv","subject":"首行"}
            }
        }))
        .unwrap();
        let Request::Assign(create) = request else {
            panic!("assign 须转交建卡");
        };
        assert_eq!(create["action"], "create");
        assert_eq!(create["assignee"], "tester/mac/tester");
        assert_eq!(create["text"], "整理文件");
        assert_eq!(create["acceptance"][0], "reports/orders.csv 首行是 id,name");
        assert_eq!(
            create["dispatch"]["output"]["reference"],
            "reports/orders.csv"
        );
    }

    #[test]
    fn unknown_action_and_fields_are_rejected() {
        assert!(Reach.call(&json!({"action":"shell"})).is_err());
        assert!(Reach.call(&json!({"action":"list","cmd":"ls"})).is_err());
    }

    #[test]
    fn session_schema_drops_ssh_and_its_arguments() {
        let schema = session_parameters();
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["list", "probe", "assign"])
        );
        assert!(schema["properties"].get("command").is_none());
        assert!(schema["properties"].get("timeout_secs").is_none());
        assert!(is_ssh_call(&json!({"action":" SSH "})));
        assert!(!is_ssh_call(&json!({"action":"assign"})));
    }

    #[test]
    fn schema_advertises_the_four_actions() {
        let schema = Reach.parameters();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["action"]));
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["list", "probe", "assign", "ssh"])
        );
    }
}
