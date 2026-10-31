//! Default local execution, explicit legacy escape hatch, never remote fallback.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use super::copilot::{self, Ev, Opts};
use super::local_model::{LocalModelAdapter, ModelConfig};
use crate::protocol::STOPPED;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Runtime {
    #[default]
    Local,
    Copilot,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(default)]
    pub runtime: Runtime,
    #[serde(default = "model")]
    pub model: String,
    #[serde(default = "address")]
    pub address: SocketAddr,
    #[serde(default = "intent_timeout")]
    timeout_ms: u64,
    #[serde(default = "exec_timeout")]
    pub execution_timeout_ms: u64,
}

fn model() -> String {
    "qwen3:4b".into()
}
fn address() -> SocketAddr {
    "127.0.0.1:11434"
        .parse()
        .expect("constant loopback address")
}
fn intent_timeout() -> u64 {
    1500
}
fn exec_timeout() -> u64 {
    120_000
}

impl Config {
    pub(crate) fn load(dir: Option<&Path>) -> Result<Self, String> {
        let text = match dir {
            Some(dir) => match std::fs::read_to_string(dir.join("local-intent.json")) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(format!("local-intent.json 读不了：{error}")),
            },
            None => None,
        };
        let runtime = match std::env::var("RUMI_RUNTIME") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(format!("RUMI_RUNTIME 无效：{error}")),
        };
        Self::parse(text.as_deref(), runtime.as_deref())
    }

    pub(crate) fn parse(text: Option<&str>, runtime: Option<&str>) -> Result<Self, String> {
        let mut config: Self = serde_json::from_str(text.unwrap_or("{}"))
            .map_err(|error| format!("local-intent.json 格式不对：{error}"))?;
        if let Some(runtime) = runtime {
            config.runtime = match runtime {
                "local" => Runtime::Local,
                "copilot" => Runtime::Copilot,
                _ => return Err("RUMI_RUNTIME 必须是 local 或 copilot".into()),
            };
        }
        if config.runtime == Runtime::Local {
            config
                .transport()
                .validate()
                .map_err(|error| format!("本地执行配置无效：{error:?}"))?;
            if !(100..=5000).contains(&config.timeout_ms) {
                return Err("意图超时必须在 100–5000 毫秒之间".into());
            }
        }
        Ok(config)
    }

    fn transport(&self) -> ModelConfig {
        ModelConfig {
            address: self.address,
            model: self.model.clone(),
            timeout: Duration::from_millis(self.execution_timeout_ms),
            max_response_bytes: 1024 * 1024,
        }
    }
}

pub(crate) async fn execute(
    config: Config,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
    side: bool,
    voice: &str,
) -> Result<String, String> {
    match config.runtime {
        Runtime::Local => run_config(config, opts, tx, cancel).await,
        Runtime::Copilot if !voice.is_empty() => copilot::run_voice(voice, opts, tx, cancel).await,
        Runtime::Copilot if side => copilot::run_side(opts, tx, cancel).await,
        Runtime::Copilot => copilot::run(opts, tx, cancel).await,
    }
}

#[allow(dead_code)]
pub(crate) async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    run_config(Config::load(crate::data_dir())?, opts, tx, cancel).await
}

#[allow(dead_code)]
pub(crate) async fn run_side(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    run(opts, tx, cancel).await
}

async fn run_config(
    config: Config,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    if let Some(rec) = &opts.rec {
        rec.section(
            &format!("prompt local {}", opts.kind),
            opts.prompt_log.as_deref().unwrap_or(&opts.prompt),
        );
    }
    let budget = Duration::from_millis(config.execution_timeout_ms);
    let policy = super::perm::load(crate::data_dir());
    let work = turn(&config, &opts, &tx, &policy);
    let result = tokio::select! {
        biased;
        _ = async { let _ = cancel.wait_for(|value| *value).await; } => Err(STOPPED.into()),
        result = tokio::time::timeout(budget,work) => match result {
            Ok(result) => result,
            Err(_) => Err("本地执行总时限已到；无 Copilot 回退".into()),
        },
    };
    if let Some(rec) = &opts.rec {
        match &result {
            Ok(text) => rec.section("result", text),
            Err(error) => rec.section("error", error),
        }
    }
    result
}

async fn turn(
    config: &Config,
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    policy: &super::perm::Policy,
) -> Result<String, String> {
    let adapter = LocalModelAdapter::new(config.transport())
        .map_err(|error| format!("本地执行配置无效：{error:?}"))?;
    crate::protocol::validate_images(&opts.images)?;
    let registry = super::tools::builtin();
    if opts.allow_tools {
        if let super::perm::Policy::Broken { message } = policy {
            return Err(format!("permissions.json 无效：{message}"));
        }
    }
    let definitions = if opts.allow_tools {
        registry.definitions(policy)
    } else {
        Vec::new()
    };
    let (identity, input) = if matches!(opts.kind, "steer" | "compact") {
        let (identity, input) = super::prompt::split_turn(&opts.prompt);
        (identity.to_string(), input.to_string())
    } else {
        super::prompt::local_turn(&opts.prompt, opts.kind == "chat")
    };
    let mut user = json!({"role":"user","content":input});
    if !opts.images.is_empty() {
        user["images"] = json!(opts
            .images
            .iter()
            .map(|image| &image.data)
            .collect::<Vec<_>>());
    }
    let mut messages = vec![json!({"role":"system","content":identity}), user];
    for round in 0..8 {
        tx.send(Ev::Status("正在本机推理中".into()))
            .await
            .map_err(|_| "本地执行事件通道已关闭".to_string())?;
        tx.send(Ev::Trace(format!("local model round {}", round + 1)))
            .await
            .map_err(|_| "本地执行事件通道已关闭".to_string())?;
        let mut payload = json!({"model":config.model,"messages":messages,"stream":false,"think":false,
            "options":{"temperature":0,"num_predict":2048}});
        if !definitions.is_empty() {
            payload["tools"] = json!(definitions
                .iter()
                .map(|definition| json!({"type":"function","function":definition}))
                .collect::<Vec<_>>());
        }
        let response = adapter
            .chat_response(payload)
            .await
            .map_err(|error| format!("本地模型执行失败（无回退）：{error:?}"))?;
        if response
            .get("done_reason")
            .is_some_and(|reason| reason != "stop")
        {
            return Err("本地模型未正常结束或达到生成上限；无回退".into());
        }
        let message = &response["message"];
        if message["role"] != "assistant" {
            return Err("本地模型响应角色无效".into());
        }
        let content = message["content"].as_str().ok_or("本地模型响应缺少文本")?;
        let calls = match message.get("tool_calls") {
            None => &[][..],
            Some(value) => value
                .as_array()
                .ok_or("本地模型 tool_calls 不是数组")?
                .as_slice(),
        };
        if calls.is_empty() {
            if content.trim().is_empty() {
                return Err("本地模型返回空文本；无回退".into());
            }
            tx.send(Ev::Milestone("本机推理完成".into()))
                .await
                .map_err(|_| "本地执行事件通道已关闭".to_string())?;
            return Ok(content.to_string());
        }
        if !opts.allow_tools || calls.len() > 8 {
            return Err("本地模型请求未授权工具或工具数量超限".into());
        }
        // Rebuild messages: discard thinking and model-added metadata.
        messages.push(json!({"role":"assistant","content":content,"tool_calls":calls}));
        for call in calls {
            let function = &call["function"];
            let name = function["name"].as_str().ok_or("工具调用缺少名字")?;
            let raw_args = &function["arguments"];
            let parsed_args;
            let args = match raw_args {
                serde_json::Value::String(text) => {
                    parsed_args = serde_json::from_str(text).map_err(|error| {
                        format!("本地工具参数无效：工具 {name} 的 arguments 不是 JSON 对象（{error}）")
                    })?;
                    &parsed_args
                }
                other => other,
            };
            let definition = definitions
                .iter()
                .find(|definition| definition["name"] == name)
                .ok_or("本地模型请求未授权工具")?;
            super::local_model::validate_schema(&definition["parameters"], 0)
                .and_then(|_| {
                    super::local_model::validate_output(&definition["parameters"], args, 0)
                })
                .map_err(|error| {
                    format!("本地工具参数无效：工具 {name} args={args} err={error:?}")
                })?;
            if !policy.allow(name) {
                return Err(format!("本地工具未授权：{name}"));
            }
            tx.send(Ev::Milestone("本机工具调用中".into()))
                .await
                .map_err(|_| "本地执行事件通道已关闭".to_string())?;
            let tool = registry
                .get(name)
                .ok_or_else(|| format!("本地工具不存在：{name}"))?;
            let output = tool
                .call(args)
                .map_err(|error| format!("本地工具失败：{error}"))?;
            if name == "rumi_plan" {
                tx.send(Ev::Plan(super::tools::plan::parse(args)?))
                    .await
                    .map_err(|_| "本地执行事件通道已关闭".to_string())?;
            }
            let result = output.to_string();
            if result.len() > 64 * 1024 {
                return Err("本地工具结果超过 64 KiB".into());
            }
            messages.push(json!({"role":"tool","tool_name":name,"content":result}));
        }
    }
    Err("本地执行达到 8 轮上限；无回退".into())
}

use super::perm::PermissionPolicy;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::post, Json, Router};
    use serde_json::Value;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    struct Mock {
        config: Config,
        requests: Arc<Mutex<Vec<Value>>>,
        server: tokio::task::JoinHandle<()>,
    }
    impl Drop for Mock {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn reply(content: &str) -> Value {
        json!({"message":{"role":"assistant","content":content},"done":true})
    }
    fn echo() -> Value {
        json!({"message":{"role":"assistant","content":"","thinking":"PRIVATE_REASON",
            "tool_calls":[{"function":{"name":"rumi_echo","arguments":{"text":"PRIVATE_TOOL"}}}]},"done":true})
    }
    fn opts(tools: bool) -> Opts {
        Opts {
            bin: "must-not-start-copilot".into(),
            cwd: std::env::current_dir().unwrap(),
            prompt: "mock".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "test",
            allow_tools: tools,
            rec: None,
        }
    }
    async fn mock(replies: Vec<Value>, status: StatusCode, delay: Duration) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let config = Config::parse(
            Some(
                &json!({"model":"mock","address":address.to_string(),"execution_timeout_ms":1000})
                    .to_string(),
            ),
            None,
        )
        .unwrap();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().route(
            "/api/chat",
            post(move |Json(input): Json<Value>| {
                let body = replies.lock().unwrap().pop_front().unwrap_or_else(echo);
                seen.lock().unwrap().push(input);
                async move {
                    tokio::time::sleep(delay).await;
                    (status, Json(body))
                }
            }),
        );
        Mock {
            config,
            requests,
            server: tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }),
        }
    }
    async fn ask(
        mock: &Mock,
        opts: Opts,
        policy: super::super::perm::Policy,
    ) -> (Result<String, String>, Vec<Ev>) {
        let (tx, mut rx) = mpsc::channel(32);
        let work = async move { turn(&mock.config, &opts, &tx, &policy).await };
        let collect = async {
            let mut events = Vec::new();
            while let Some(ev) = rx.recv().await {
                events.push(ev);
            }
            events
        };
        let (result, events) = tokio::join!(work, collect);
        (result, events)
    }

    #[test]
    fn default_local_and_only_explicit_copilot_selection() {
        let config = Config::parse(None, None).unwrap();
        assert_eq!(config.runtime, Runtime::Local);
        assert_eq!(config.model, "qwen3:4b");
        assert_eq!(config.execution_timeout_ms, 120_000);
        let text = r#"{"model":"qwen3:4b","address":"127.0.0.1:11434","timeout_ms":1500}"#;
        assert_eq!(
            Config::parse(Some(text), None).unwrap().runtime,
            Runtime::Local
        );
        assert_eq!(
            Config::parse(Some(text), Some("copilot")).unwrap().runtime,
            Runtime::Copilot
        );
        assert_eq!(
            Config::parse(Some(r#"{"runtime":"copilot"}"#), None)
                .unwrap()
                .runtime,
            Runtime::Copilot
        );
        assert_eq!(
            Config::parse(Some(r#"{"runtime":"copilot"}"#), Some("local"))
                .unwrap()
                .runtime,
            Runtime::Local
        );
        assert!(Config::parse(None, Some("")).is_err());
        assert!(Config::parse(Some(r#"{"runtime":"other"}"#), None).is_err());
        for text in [
            r#"{"model":"x-cloud"}"#,
            r#"{"address":"192.0.2.1:11434"}"#,
            r#"{"execution_timeout_ms":120001}"#,
            r#"{"execution_timeout_ms":0}"#,
            r#"{"timeout_ms":6000}"#,
            r#"{"unexpected":true}"#,
        ] {
            assert!(Config::parse(Some(text), None).is_err(), "{text}");
        }
    }

    #[tokio::test]
    async fn local_dispatch_text_never_starts_copilot_even_with_voice() {
        let mock = mock(vec![reply("answer")], StatusCode::OK, Duration::ZERO).await;
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel, cancel) = watch::channel(false);
        let (answer, events) = tokio::join!(
            execute(
                mock.config.clone(),
                opts(false),
                tx,
                cancel,
                true,
                "mounted-agent"
            ),
            async {
                let mut events = Vec::new();
                while let Some(ev) = rx.recv().await {
                    events.push(ev);
                }
                events
            }
        );
        assert_eq!(answer.unwrap(), "answer");
        assert!(events.iter().any(|ev| matches!(ev, Ev::Status(_))));
        assert!(events.iter().any(|ev| matches!(ev, Ev::Trace(_))));
        let input = &mock.requests.lock().unwrap()[0];
        assert_eq!(input["model"], "mock");
        assert_eq!(input["stream"], false);
        assert_eq!(input["think"], false);
        assert!(input.get("tools").is_none());
    }

    #[tokio::test]
    async fn local_chat_request_uses_short_identity_and_current_message_before_history() {
        let mock = mock(vec![reply("我是 rumi-bot")], StatusCode::OK, Duration::ZERO).await;
        let mut input = opts(false);
        input.kind = "chat";
        input.prompt = super::super::prompt::assemble(
            &super::super::prompt::loop_contract(super::super::prompt::DEFAULT_AGENT),
            super::super::prompt::CHAN_ROOM,
            &[("bot", "你好！有什么想聊的吗？"), ("ada", "我是素食者")],
            "",
            "ada",
            "你是谁",
        );
        let (answer, _) = ask(&mock, input, super::super::perm::Policy::AllowAll).await;
        assert_eq!(answer.unwrap(), "我是 rumi-bot");
        let requests = mock.requests.lock().unwrap();
        let messages = &requests[0]["messages"];
        let system = messages[0]["content"].as_str().unwrap();
        let user = messages[1]["content"].as_str().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        assert!(system.contains("你的名字是 rumi-bot。"));
        assert!(system.contains(super::super::prompt::CHAT_CONTRACT));
        assert!(!system.contains("必须明确自报"));
        assert!(!system.contains("你好！有什么想聊的吗"));
        assert!(!system.contains("RUMI_LOOP {"));
        assert!(user.starts_with("当前消息（来自 ada）:\n你是谁"));
        assert!(user.contains("我是素食者"));
        assert!(!user.contains("有什么想聊的吗"));
    }

    #[tokio::test]
    async fn local_steer_and_compact_keep_their_specialized_prompts() {
        for kind in ["steer", "compact"] {
            let mock = mock(vec![reply("answer")], StatusCode::OK, Duration::ZERO).await;
            let mut input = opts(false);
            input.kind = kind;
            input.prompt = "只输出规定格式，不回答闲聊。".into();
            let (answer, _) = ask(&mock, input, super::super::perm::Policy::AllowAll).await;
            assert_eq!(answer.unwrap(), "answer");
            let requests = mock.requests.lock().unwrap();
            assert_eq!(requests[0]["messages"][0]["content"], "");
            assert_eq!(
                requests[0]["messages"][1]["content"],
                "只输出规定格式，不回答闲聊。"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires the already installed qwen2.5:3b on loopback Ollama"]
    async fn local_qwen25_answers_identity_and_hunger_without_greeting_echo() {
        let config = Config::parse(Some(r#"{"model":"qwen2.5:3b"}"#), None).unwrap();
        for text in ["你是谁", "我饿了"] {
            let mut input = opts(false);
            input.kind = "chat";
            input.prompt = super::super::prompt::assemble(
                &super::super::prompt::loop_contract(super::super::prompt::DEFAULT_AGENT),
                super::super::prompt::CHAN_ROOM,
                &[
                    ("ada", "你好"),
                    ("rumi-bot", "你好！有什么想聊的吗？"),
                    ("ada", "你好"),
                    ("rumi-bot", "你好！有什么想聊的吗？"),
                    ("ada", "我不吃辣"),
                    ("rumi-bot", "你好！有什么想聊的吗？"),
                    ("ada", "你好"),
                    ("rumi-bot", "你好！有什么想聊的吗？"),
                ],
                "",
                "ada",
                text,
            );
            let (tx, mut rx) = mpsc::channel(32);
            let (_cancel, cancel) = watch::channel(false);
            let (result, _) = tokio::join!(
                execute(config.clone(), input, tx, cancel, false, ""),
                async { while rx.recv().await.is_some() {} }
            );
            let answer = result.unwrap();
            println!("{text}: {answer}");
            assert!(!answer.contains("有什么想聊的吗"), "{answer}");
            assert!(!answer.contains("RUMI_LOOP"), "{answer}");
            if text == "你是谁" {
                assert!(answer.contains("rumi-bot"), "{answer}");
            } else {
                assert!(
                    ["吃", "饭", "餐", "食", "面", "饿"]
                        .iter()
                        .any(|word| answer.contains(word)),
                    "{answer}"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_tool_roundtrip_and_private_progress() {
        let mock = mock(vec![echo(), reply("final")], StatusCode::OK, Duration::ZERO).await;
        let (result, events) = ask(&mock, opts(true), super::super::perm::Policy::AllowAll).await;
        assert_eq!(result.unwrap(), "final");
        for ev in events {
            if let Ev::Status(text) | Ev::Milestone(text) | Ev::Trace(text) = ev {
                assert!(!text.contains("PRIVATE"));
            }
        }
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["tools"][0]["type"], "function");
        let transcript = &requests[1]["messages"];
        assert_eq!(transcript[3]["role"], "tool");
        assert_eq!(transcript[3]["tool_name"], "rumi_echo");
        assert_eq!(transcript[3]["content"], "\"PRIVATE_TOOL\"");
        assert!(!transcript.to_string().contains("PRIVATE_REASON"));
    }

    #[tokio::test]
    async fn plan_reports_structured_events_and_broken_policy_stops_before_http() {
        let mut call = echo();
        call["message"]["tool_calls"][0]["function"] = json!({
            "name":"rumi_plan","arguments":{"items":[{"id":"one","title":"Verify","status":"in_progress"}]}
        });
        let mock = mock(vec![call, reply("done")], StatusCode::OK, Duration::ZERO).await;
        let (answer, events) = ask(
            &mock,
            opts(true),
            super::super::perm::Policy::AllowList {
                patterns: vec!["rumi_plan".into()],
            },
        )
        .await;
        assert_eq!(answer.unwrap(), "done");
        assert!(events.iter().any(
            |event| matches!(event, Ev::Plan(items) if items.len() == 1 && items[0].id == "one")
        ));
        assert_eq!(
            mock.requests.lock().unwrap()[0]["tools"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let error = ask(
            &mock,
            opts(true),
            super::super::perm::Policy::Broken {
                message: "broken fixture".into(),
            },
        )
        .await
        .0
        .unwrap_err();
        assert!(error.contains("permissions.json"));
        assert_eq!(mock.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn disabled_denied_unknown_and_bad_tool_arguments_fail_closed() {
        let denied = super::super::perm::Policy::AllowList {
            patterns: Vec::new(),
        };
        let mock = mock(
            vec![
                echo(),
                echo(),
                echo(),
                {
                    let mut call = echo();
                    call["message"]["tool_calls"][0]["function"]["arguments"] = json!({"text":1});
                    call
                },
                {
                    let mut call = echo();
                    call["message"]["tool_calls"][0]["function"]["name"] = json!("shell");
                    call
                },
            ],
            StatusCode::OK,
            Duration::ZERO,
        )
        .await;
        assert!(
            ask(&mock, opts(false), super::super::perm::Policy::AllowAll)
                .await
                .0
                .is_err()
        );
        assert!(ask(&mock, opts(true), denied).await.0.is_err());
        assert!(
            ask(&mock, opts(false), super::super::perm::Policy::AllowAll)
                .await
                .0
                .is_err()
        );
        assert!(ask(&mock, opts(true), super::super::perm::Policy::AllowAll)
            .await
            .0
            .is_err());
        assert!(ask(&mock, opts(true), super::super::perm::Policy::AllowAll)
            .await
            .0
            .is_err());
        assert!(mock.requests.lock().unwrap()[1].get("tools").is_none());
    }

    #[tokio::test]
    async fn malformed_http_timeout_size_and_round_limit_are_errors() {
        for body in [
            json!({"done":true,"done_reason":"length","message":{"role":"assistant","content":"truncated"}}),
            json!({"done":false,"message":{"role":"assistant","content":"x"}}),
            json!({"done":true,"message":{"role":"assistant","content":1}}),
            json!({"done":true,"message":{"role":"assistant","content":"","tool_calls":{}}}),
            reply(""),
        ] {
            let mock = mock(vec![body], StatusCode::OK, Duration::ZERO).await;
            assert!(
                ask(&mock, opts(false), super::super::perm::Policy::AllowAll)
                    .await
                    .0
                    .is_err()
            );
        }
        for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::FOUND] {
            let mock = mock(vec![reply("must not succeed")], status, Duration::ZERO).await;
            assert!(
                ask(&mock, opts(false), super::super::perm::Policy::AllowAll)
                    .await
                    .0
                    .is_err()
            );
        }
        let mut delayed = mock(vec![reply("late")], StatusCode::OK, Duration::from_secs(1)).await;
        delayed.config.execution_timeout_ms = 100;
        assert!(
            ask(&delayed, opts(false), super::super::perm::Policy::AllowAll)
                .await
                .0
                .is_err()
        );
        let large = mock(
            vec![reply(&"x".repeat(1024 * 1024))],
            StatusCode::OK,
            Duration::ZERO,
        )
        .await;
        assert!(
            ask(&large, opts(false), super::super::perm::Policy::AllowAll)
                .await
                .0
                .is_err()
        );
        let infinite = mock(Vec::new(), StatusCode::OK, Duration::ZERO).await;
        assert!(
            ask(&infinite, opts(true), super::super::perm::Policy::AllowAll)
                .await
                .0
                .unwrap_err()
                .contains("8")
        );
        assert_eq!(infinite.requests.lock().unwrap().len(), 8);
        let mut oversized = opts(false);
        oversized.prompt = "x".repeat(128 * 1024);
        assert!(
            ask(&infinite, oversized, super::super::perm::Policy::AllowAll)
                .await
                .0
                .is_err()
        );
        assert_eq!(infinite.requests.lock().unwrap().len(), 8);
    }

    #[tokio::test]
    async fn unavailable_and_cancel_never_fall_back() {
        let mut mock = mock(vec![reply("late")], StatusCode::OK, Duration::from_secs(5)).await;
        let (tx, _rx) = mpsc::channel(32);
        let (cancel_tx, cancel) = watch::channel(false);
        let (result, _) = tokio::join!(
            execute(mock.config.clone(), opts(false), tx, cancel, false, ""),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel_tx.send(true).unwrap();
            }
        );
        assert_eq!(result.unwrap_err(), STOPPED);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        mock.config.address = listener.local_addr().unwrap();
        drop(listener);
        let (tx, _rx) = mpsc::channel(32);
        let (_cancel, cancel) = watch::channel(false);
        assert!(
            execute(mock.config.clone(), opts(false), tx, cancel, false, "")
                .await
                .unwrap_err()
                .contains("Unavailable")
        );
    }

    #[tokio::test]
    async fn execution_budget_is_total_not_per_http_round() {
        let mut mock = mock(
            vec![echo(), reply("too late")],
            StatusCode::OK,
            Duration::from_millis(100),
        )
        .await;
        mock.config.execution_timeout_ms = 150;
        let (tx, _rx) = mpsc::channel(32);
        let (_cancel, cancel) = watch::channel(false);
        let error = execute(mock.config.clone(), opts(true), tx, cancel, false, "")
            .await
            .unwrap_err();
        assert!(error.contains("总时限"), "{error}");
        assert_eq!(mock.requests.lock().unwrap().len(), 2);
    }
}
