//! `rumi_reach`：名册、探活、派单、远端命令。
//!
//! 本文件只管参数面与校验，怎么走由 `crate::reach` 决定；人工通道 `rumi channel reach` 共用同一入口。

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
}

/// 校验后的调用。参数面在进线程前定死，缺参不碰 Hub 也不起进程。
#[derive(Debug)]
enum Request {
    List,
    Probe(String),
    Assign(String, String),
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
                "timeout_secs":{"type":"integer","description":prompt::TIMEOUT_SECS}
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
                    Request::Assign(target, text) => crate::reach::assign(&target, &text).await,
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
        Action::Assign => Ok(Request::Assign(
            require_target(target)?,
            nonempty(args.text.as_deref())
                .ok_or("assign 需要 text：要这个目标做什么")?
                .to_owned(),
        )),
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
    fn unknown_action_and_fields_are_rejected() {
        assert!(Reach.call(&json!({"action":"shell"})).is_err());
        assert!(Reach.call(&json!({"action":"list","cmd":"ls"})).is_err());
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
