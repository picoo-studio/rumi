//! `rumi_dsbot`：给 DS-Bot 发消息——通知写长期记忆，任务走 chat 接口。
//!
//! 本文件只管参数面与校验；信封前缀、两个端点和配置读取都在 `crate::dsbot`。

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::prompts::tools::dsbot as prompt;

pub(crate) const NAME: &str = "rumi_dsbot";

pub struct Dsbot;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Bots,
    Notice,
    Task,
    Run,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: Action,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    wait_secs: Option<u64>,
    #[serde(default)]
    run_id: Option<String>,
}

/// 校验后的调用。bot 缺省留到运行时按配置回落。
#[derive(Debug)]
enum Request {
    Bots,
    Notice(Option<String>, String),
    Task(Option<String>, String, Option<String>, u64),
    Run(String),
}

impl Tool for Dsbot {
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
                "action":{"type":"string","enum":["bots","notice","task","run"],"description":prompt::ACTION},
                "bot":{"type":"string","description":prompt::BOT},
                "text":{"type":"string","description":prompt::TEXT},
                "title":{"type":"string","description":prompt::TITLE},
                "wait_secs":{"type":"integer","description":prompt::WAIT_SECS},
                "run_id":{"type":"string","description":prompt::RUN_ID}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args: Args = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_dsbot 参数无效：{error}"))?;
        let request = prepare(args)?;
        super::run_async_in_new_thread(
            "rumi_dsbot 运行时创建失败",
            "rumi_dsbot 线程异常退出",
            move || async move {
                let settings = crate::dsbot::settings(&crate::data_dir_or_default())?;
                match request {
                    Request::Bots => crate::dsbot::bots(&settings).await,
                    Request::Notice(bot, text) => {
                        let bot = crate::dsbot::resolve_bot(&settings, bot.as_deref())?;
                        crate::dsbot::notice(&settings, &bot, &text).await
                    }
                    Request::Task(bot, text, title, wait_secs) => {
                        let bot = crate::dsbot::resolve_bot(&settings, bot.as_deref())?;
                        crate::dsbot::task(&settings, &bot, &text, title.as_deref(), wait_secs).await
                    }
                    Request::Run(run_id) => crate::dsbot::run(&settings, &run_id).await,
                }
            },
        )
    }
}

fn prepare(args: Args) -> Result<Request, String> {
    let bot = nonempty(args.bot.as_deref()).map(str::to_owned);
    match args.action {
        Action::Bots => Ok(Request::Bots),
        Action::Notice => Ok(Request::Notice(bot, require_text(args.text)?)),
        Action::Task => Ok(Request::Task(
            bot,
            require_text(args.text)?,
            nonempty(args.title.as_deref()).map(str::to_owned),
            args.wait_secs.unwrap_or(0).min(crate::dsbot::WAIT_MAX_SECS),
        )),
        Action::Run => Ok(Request::Run(
            nonempty(args.run_id.as_deref())
                .ok_or("run 需要 run_id：task 回执里的 run_id")?
                .to_owned(),
        )),
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn require_text(text: Option<String>) -> Result<String, String> {
    nonempty(text.as_deref())
        .map(str::to_owned)
        .ok_or_else(|| "需要 text：要发出去的正文（信封前缀会自动加）".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(args: Value) -> Result<Request, String> {
        prepare(serde_json::from_value::<Args>(args).unwrap())
    }

    #[test]
    fn notice_and_task_require_text_and_run_requires_a_run_id() {
        for args in [
            json!({"action":"notice"}),
            json!({"action":"task","text":"   "}),
            json!({"action":"run"}),
        ] {
            assert!(prepared(args.clone()).is_err(), "{args}");
        }
        let error = prepared(json!({"action":"task"})).unwrap_err();
        assert!(error.contains("text"), "{error}");
        let error = prepared(json!({"action":"run"})).unwrap_err();
        assert!(error.contains("run_id"), "{error}");
        assert!(matches!(prepared(json!({"action":"bots"})), Ok(Request::Bots)));
    }

    #[test]
    fn task_wait_defaults_to_zero_and_clamps_to_the_cap() {
        let wait = |secs: Option<u64>| {
            let mut args = json!({"action":"task","text":"做件事"});
            if let Some(secs) = secs {
                args["wait_secs"] = json!(secs);
            }
            match prepared(args).unwrap() {
                Request::Task(_, _, _, wait_secs) => wait_secs,
                _ => panic!("不是 task"),
            }
        };
        assert_eq!(
            (wait(None), wait(Some(0)), wait(Some(5)), wait(Some(9_999))),
            (0, 0, 5, crate::dsbot::WAIT_MAX_SECS)
        );
    }

    #[test]
    fn bot_is_optional_until_runtime_and_blank_becomes_none() {
        assert!(matches!(prepared(json!({"action":"notice","text":"x","bot":"  "})).unwrap(), Request::Notice(None, _)));
        assert!(matches!(prepared(json!({"action":"notice","text":"x","bot":"主助手"})).unwrap(), Request::Notice(Some(bot), _) if bot == "主助手"));
    }

    #[test]
    fn unknown_action_and_fields_are_rejected() {
        assert!(Dsbot.call(&json!({"action":"send","text":"x"})).is_err());
        assert!(Dsbot.call(&json!({"action":"bots","channel":"x"})).is_err());
    }

    #[test]
    fn schema_advertises_the_four_actions_and_no_extra_fields() {
        let schema = Dsbot.parameters();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["action"]));
        assert_eq!(schema["properties"]["action"]["enum"], json!(["bots", "notice", "task", "run"]));
        assert_eq!(Dsbot.name(), NAME);
    }
}
