//! 本地自定义工具。工作台在这里加工具，不必分叉 Copilot CLI。
//!
//! `session.create` 带上 [`advertised`]。CLI 回调 `external_tool.requested`
//! （或旧协议 `tool.call`）时在这里执行，再由 copilot 模块回
//! `session.tools.handlePendingToolCall`。
//!
//! 每次调用先问 [`crate::agent::perm::PermissionPolicy`]（数据目录的 `permissions.json`）。
//! 没有这份文件时与批准路径一样全部放行。名单里没有的工具不进 `session.create`，也不执行。
//! GitHub、Teambition、DingTalk 以后在 [`builtin`] 里再 `register` 一个工具。

pub(crate) mod aide;
pub(crate) mod devices;
mod echo;
pub(crate) mod plan;
pub(crate) mod tailscale;

use serde_json::{json, Value};

use crate::agent::perm::PermissionPolicy;

/// 一个本地工具。`name` 用 `rumi_` 前缀，避免和 Copilot 内置工具撞名。
/// CLI 只接受 `^[a-zA-Z0-9_-]+$`；点号会让整次 `session.create` 失败。
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON Schema。CLI 把它交给模型。
    fn parameters(&self) -> Value;
    fn call(&self, args: &Value) -> Result<Value, String>;
}

/// 进程内注册表。先注册的同名工具保留，后注册的同名工具被丢掉。
pub struct Registry {
    tools: Vec<Box<dyn Tool>>,
}

impl Registry {
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    pub fn register(&mut self, tool: impl Tool + 'static) -> bool {
        if self.get(tool.name()).is_some() {
            return false;
        }
        self.tools.push(Box::new(tool));
        true
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|tool| tool.name() == name)
            .map(Box::as_ref)
    }

    /// 当前策略放行、且名字能过 CLI 校验的工具。形状与 `session.create` 的 `tools` 项一致。
    pub fn definitions(&self, policy: &dyn PermissionPolicy) -> Vec<Value> {
        self.tools
            .iter()
            .filter(|tool| cli_name_ok(tool.name()) && policy.allow(tool.name()))
            .map(|tool| {
                json!({
                    "name": tool.name(),
                    "description": tool.description(),
                    "parameters": tool.parameters(),
                })
            })
            .collect()
    }
}

/// 内置工具。新工具在这里注册一行。
pub fn builtin() -> Registry {
    let mut reg = Registry::new();
    reg.register(echo::Echo);
    reg.register(aide::Aide);
    reg.register(devices::Devices);
    reg.register(plan::Plan);
    reg.register(tailscale::Tailscale);
    reg
}

fn current_policy() -> crate::agent::perm::Policy {
    crate::agent::perm::load(crate::data_dir())
}

/// `session.create` 用的 `tools` 数组。空数组表示策略一个都没放行。
pub fn advertised() -> Value {
    advertised_for(&current_policy())
}

/// 用给定策略生成 `session.create` 的 `tools` 数组。
pub fn advertised_for(policy: &dyn PermissionPolicy) -> Value {
    Value::Array(builtin().definitions(policy))
}

/// 一次调用的结果。`result_type` 是 `"success"` 或 `"failure"`。
pub struct ToolReply {
    pub text: String,
    pub result_type: &'static str,
    pub error: Option<String>,
}

impl ToolReply {
    fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            result_type: "success",
            error: None,
        }
    }

    fn failure(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            text: text.clone(),
            result_type: "failure",
            error: Some(text),
        }
    }

    fn wire(&self) -> Value {
        let mut result = json!({
            "textResultForLlm": self.text,
            "resultType": self.result_type,
        });
        if let Some(err) = &self.error {
            result["error"] = Value::String(err.clone());
        }
        result
    }
}

/// Copilot CLI: `/^[a-zA-Z0-9_-]+$/`. Anything else fails the whole `session.create`.
fn cli_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 按策略执行一个已注册工具。未知工具和拒绝都不调用 `call`。
pub fn invoke(
    reg: &Registry,
    policy: &dyn PermissionPolicy,
    name: &str,
    args: &Value,
) -> ToolReply {
    if !policy.allow(name) {
        return ToolReply::failure(format!("工具未获授权: {name}"));
    }
    let Some(tool) = reg.get(name) else {
        return ToolReply::failure(format!("未知工具: {name}"));
    };
    match tool.call(args) {
        Ok(value) => ToolReply::success(text_of(value)),
        Err(err) => ToolReply::failure(err),
    }
}

fn invoke_builtin(name: &str, args: &Value) -> ToolReply {
    invoke(&builtin(), &current_policy(), name, args)
}

fn text_of(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

/// 协议 v3：`external_tool.requested` → `session.tools.handlePendingToolCall` 的参数。
/// 会话与请求 id 在执行工具前校验；坏请求必须显式失败，不能留下悬空等待。
pub fn handle_event(sid: &str, event: &Value) -> Result<Option<Value>, String> {
    if event.get("type").and_then(Value::as_str) != Some("external_tool.requested") {
        return Ok(None);
    }
    if sid.trim().is_empty() {
        return Err("Missing sessionId in session.tools.handlePendingToolCall".into());
    }
    let data = event.get("data").ok_or("external_tool.requested 缺 data")?;
    let request_id = data
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or("external_tool.requested 缺 requestId")?;
    let name = data
        .get("toolName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or("external_tool.requested 缺 toolName")?;
    let args = data.get("arguments").cloned().unwrap_or(Value::Null);
    Ok(Some(json!({
        "sessionId": sid,
        "requestId": request_id,
        "result": invoke_builtin(name, &args).wire(),
    })))
}

/// 协议 v2：`tool.call` 的 JSON-RPC `result`。失败也走 result，不走 JSON-RPC error。
pub fn tool_call_result(params: &Value) -> Value {
    let name = params.get("toolName").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    json!({ "result": invoke_builtin(name, &args).wire() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::perm::default_policy;

    struct Deny;

    impl PermissionPolicy for Deny {
        fn allow(&self, _tool: &str) -> bool {
            false
        }
    }

    struct Named(&'static str);

    impl Tool for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        fn description(&self) -> &'static str {
            "test"
        }
        fn parameters(&self) -> Value {
            json!({})
        }
        fn call(&self, _: &Value) -> Result<Value, String> {
            Ok(Value::String("ran".into()))
        }
    }

    #[test]
    fn echo_returns_text() {
        let reply = invoke(
            &builtin(),
            &default_policy(),
            "rumi_echo",
            &json!({"text": "ping"}),
        );
        assert_eq!(reply.result_type, "success");
        assert_eq!(reply.text, "ping");
        assert!(reply.error.is_none());
    }

    #[test]
    fn echo_requires_text() {
        let reply = invoke(&builtin(), &default_policy(), "rumi_echo", &json!({}));
        assert_eq!(reply.result_type, "failure");
        assert!(reply.text.contains("text"));
    }

    #[test]
    fn unknown_tool_is_a_failure() {
        let reply = invoke(&Registry::new(), &default_policy(), "rumi_echo", &json!({}));
        assert_eq!(reply.result_type, "failure");
        assert!(reply.text.contains("未知工具"));
    }

    #[test]
    fn deny_policy_blocks_before_call() {
        let mut reg = Registry::new();
        assert!(reg.register(Named("rumi_echo")));
        let reply = invoke(&reg, &Deny, "rumi_echo", &json!({"text": "x"}));
        assert_eq!(reply.result_type, "failure");
        assert!(reply.text.contains("未获授权"));
        assert_ne!(reply.text, "ran");
        assert!(reg.definitions(&Deny).is_empty());
    }

    #[test]
    fn duplicate_name_keeps_the_first() {
        let mut reg = Registry::new();
        assert!(reg.register(Named("rumi_echo")));
        assert!(!reg.register(super::echo::Echo));
        let reply = invoke(&reg, &default_policy(), "rumi_echo", &json!({}));
        assert_eq!(reply.text, "ran");
    }

    #[test]
    fn advertised_lists_echo_schema() {
        let tools = advertised();
        let echo = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "rumi_echo")
            .unwrap();
        assert!(echo["description"].as_str().unwrap().contains("rumi_echo"));
        assert_eq!(echo["parameters"]["properties"]["text"]["type"], "string");
        assert!(echo.get("handler").is_none());
        for tool in tools.as_array().unwrap() {
            assert!(cli_name_ok(tool["name"].as_str().unwrap()));
        }
    }

    #[test]
    fn advertised_includes_tailscale_tool() {
        let tools = advertised();
        let tailscale = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "rumi_tailscale")
            .unwrap();
        assert!(tailscale["description"]
            .as_str()
            .unwrap()
            .contains("tailnet"));
        assert_eq!(
            tailscale["parameters"]["properties"]["action"]["enum"],
            json!(["status", "ssh"])
        );
    }

    #[test]
    fn dotted_name_is_not_advertised() {
        let mut reg = Registry::new();
        assert!(reg.register(Named("rumi.echo")));
        assert!(reg.definitions(&default_policy()).is_empty());
        let reply = invoke(&reg, &default_policy(), "rumi.echo", &json!({"text": "x"}));
        assert_eq!(reply.text, "ran");
    }

    #[test]
    fn allowlist_omits_echo_until_it_is_named() {
        let shell_only = crate::agent::perm::Policy::AllowList {
            patterns: vec!["shell".into()],
        };
        assert!(advertised_for(&shell_only).as_array().unwrap().is_empty());
        let reply = invoke(&builtin(), &shell_only, "rumi_echo", &json!({"text": "x"}));
        assert_eq!(reply.result_type, "failure");
        assert!(reply.text.contains("未获授权"));

        let named = crate::agent::perm::Policy::AllowList {
            patterns: vec!["rumi_*".into()],
        };
        assert_eq!(advertised_for(&named)[0]["name"], "rumi_echo");
        let reply = invoke(&builtin(), &named, "rumi_echo", &json!({"text": "ok"}));
        assert_eq!(reply.text, "ok");
    }

    #[test]
    fn empty_or_broken_policy_advertises_nothing() {
        let empty = crate::agent::perm::Policy::AllowList { patterns: vec![] };
        let broken = crate::agent::perm::Policy::Broken {
            message: "不是合法的 JSON".into(),
        };
        assert!(advertised_for(&empty).as_array().unwrap().is_empty());
        assert!(advertised_for(&broken).as_array().unwrap().is_empty());
    }

    #[test]
    fn external_tool_event_runs_echo() {
        let event = json!({
            "type": "external_tool.requested",
            "data": {
                "requestId": "req-1",
                "toolCallId": "call-1",
                "toolName": "rumi_echo",
                "arguments": {"text": "pong"}
            }
        });
        let body = handle_event("session-1", &event).unwrap().unwrap();
        assert_eq!(body["sessionId"], "session-1");
        assert!(handle_event("", &event)
            .unwrap_err()
            .contains("Missing sessionId"));
        assert_eq!(body["requestId"], "req-1");
        assert_eq!(body["result"]["textResultForLlm"], "pong");
        assert_eq!(body["result"]["resultType"], "success");
        assert!(body["result"].get("error").is_none());
    }

    #[test]
    fn other_events_are_ignored() {
        assert!(handle_event("s", &json!({"type": "assistant.message"}))
            .unwrap()
            .is_none());
        assert!(handle_event(
            "s",
            &json!({
                "type": "external_tool.requested",
                "data": {"toolName": "rumi_echo"}
            })
        )
        .is_err());
    }

    #[test]
    fn tool_call_v2_returns_result_object() {
        let result = tool_call_result(&json!({
            "sessionId": "s",
            "toolCallId": "c",
            "toolName": "rumi_echo",
            "arguments": {"text": "v2"}
        }));
        assert_eq!(result["result"]["textResultForLlm"], "v2");
        assert_eq!(result["result"]["resultType"], "success");
    }

    #[test]
    fn tool_call_v2_unknown_is_still_a_result() {
        let result = tool_call_result(&json!({"toolName": "rumi_missing"}));
        assert_eq!(result["result"]["resultType"], "failure");
        assert!(result["result"]["error"]
            .as_str()
            .unwrap()
            .contains("未知工具"));
    }
}
