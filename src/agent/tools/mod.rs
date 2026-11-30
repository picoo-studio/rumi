//! 本地自定义工具。工作台在这里加工具，不必分叉 LLM CLI。
//!
//! `session.create` 带上 [`advertised`]。CLI 回调 `external_tool.requested`
//! （或旧协议 `tool.call`）时在这里执行，再由 copilot 模块回
//! `session.tools.handlePendingToolCall`。
//!
//! 每次调用先问 [`crate::security::perm::PermissionPolicy`]（数据目录的 `permissions.json`）。
//! 没有这份文件时与批准路径一样全部放行。名单里没有的工具不进 `session.create`，也不执行。
//! GitHub、Teambition、DingTalk 以后在 [`builtin`] 里再 `register` 一个工具。

pub(crate) mod aide;
pub(crate) mod bot;
pub(crate) mod cron;
pub(crate) mod devices;
pub(crate) mod list;
pub(crate) mod note;
pub(crate) mod plan;
pub(crate) mod reach;
pub(crate) mod tailscale;
pub(crate) mod task;

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::{collections::HashMap, future::Future, thread};

use rig_core::message::ToolName;
use rig_core::serve::adapters::ToolAdapter;
use rig_core::tool::{DynamicTool, Tool as RigTool, ToolExecutionError, ToolOutput};
use rmcp::model::{CallToolResult, ContentBlock, Tool as McpTool};
use serde_json::{json, Value};

use crate::agent::brakes::ShellTimeoutSettings;
use crate::security::perm::PermissionPolicy;

/// 一个本地工具。`name` 用 `rumi_` 前缀，避免和 LLM 内置工具撞名。
/// CLI 只接受 `^[a-zA-Z0-9_-]+$`；点号会让整次 `session.create` 失败。
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON Schema。CLI 把它交给模型。
    fn parameters(&self) -> Value;
    fn call(&self, args: &Value) -> Result<Value, String>;
    /// 带任务上下文的调用。`task_ctx` 是当前会话绑定的任务 id（无则 None）；
    /// 默认忽略上下文直接转发 `call`。
    fn call_task(&self, args: &Value, _task_ctx: Option<&str>) -> Result<Value, String> {
        self.call(args)
    }
}

/// 会话（引擎 sid）→ 任务 id 的进程内绑定。任务会话的工具调用从这里取上下文；
/// 查不到就 fail open，不当产品取舍。
static SESSION_TASK: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn session_task_map() -> &'static Mutex<HashMap<String, String>> {
    SESSION_TASK.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register_session_task(sid: &str, task_id: &str) {
    session_task_map()
        .lock()
        .unwrap()
        .insert(sid.to_string(), task_id.to_string());
}

pub(crate) fn unregister_session_task(sid: &str) {
    session_task_map().lock().unwrap().remove(sid);
}

pub(crate) fn session_task(sid: &str) -> Option<String> {
    session_task_map().lock().unwrap().get(sid).cloned()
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
        rmcp_tools_for(&self.tools, policy)
            .into_iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description.unwrap_or_default(),
                    "parameters": tool.input_schema,
                })
            })
            .collect()
    }
}

fn core_builtin() -> Registry {
    let mut reg = Registry::new();
    reg.register(devices::Devices);
    reg.register(reach::Reach);
    reg.register(bot::Bot);
    reg.register(task::Task);
    reg.register(cron::Cron);
    reg.register(plan::Plan);
    reg.register(note::Note);
    reg.register(aide::Aide);
    reg
}

fn current_policy() -> crate::security::perm::Policy {
    crate::security::perm::load(crate::data_dir())
}

const CODING_TOOL_NAMES: [&str; 6] = ["read", "write", "edit", "search", "list", "shell"];

pub(crate) fn tool_exists_in_system(name: &str) -> bool {
    if CODING_TOOL_NAMES.contains(&name) {
        return true;
    }
    let reg = core_builtin();
    reg.get(name).is_some()
}

pub(crate) fn advertised_rig_for_session(
    kind: &str,
    allow_tools: bool,
    cwd: &Path,
    session_tools: &std::collections::HashSet<String>,
    shell_timeout: ShellTimeoutSettings,
    task_id: Option<&str>,
) -> Vec<DynamicTool> {
    advertised_rig_for_session_with_policy(
        &current_policy(),
        kind,
        allow_tools,
        cwd,
        session_tools,
        shell_timeout,
        task_id,
    )
}

/// `session.create` 用的 `tools` 数组。空数组表示策略一个都没放行。
pub fn advertised() -> Value {
    advertised_for(&current_policy())
}

/// 用给定策略生成 `session.create` 的 `tools` 数组。
pub fn advertised_for(policy: &dyn PermissionPolicy) -> Value {
    Value::Array(core_builtin().definitions(policy))
}

fn advertised_rig_for_at(
    policy: &dyn PermissionPolicy,
    cwd: Option<&Path>,
    shell_timeout: ShellTimeoutSettings,
    task_id: Option<&str>,
) -> Vec<DynamicTool> {
    let mut tools = rig_tools_for(&core_builtin().tools, policy, task_id);
    tools.extend(coding_tools_for(policy, cwd, shell_timeout));
    tools
}

/// 必载核心：任务/计划是会话骨架，note 是 rumi 的核心概念，永远在场。
pub const ALWAYS_ON_TOOLS: [&str; 3] = ["rumi_task", "rumi_plan", "rumi_note"];

/// 懒加载工具索引：只列名字+一句话，不占 schema 位；首次调用经授权后装载。
const LAZY_INDEX: [(&str, &str); 11] = [
    ("rumi_devices", "列出 hub 设备与 agent 目标"),
    ("rumi_reach", "单入口抵达一台机器"),
    ("rumi_bot", "bot 生命周期与 bot 间消息"),
    ("rumi_cron", "定时任务管理"),
    ("rumi_aide", "AIDE 会话管理"),
    ("read", "读取文件（≤2000行/50KB）"),
    ("write", "整写文件（父目录自动建）"),
    ("edit", "按精确文本替换改文件"),
    ("search", "正则搜索文件内容"),
    ("list", "受限列目录（深度/条数有界）"),
    ("shell", "工作区内执行 shell 命令"),
];

/// 懒加载索引段，注入 preamble。与已装载集合（session_tools）互斥：已装载的名字不再出现在索引里。
pub fn lazy_index_section(active: &std::collections::HashSet<String>) -> String {
    let mut out = String::from(
        "\n## 懒加载工具\n以下工具未装载，需要时直接调用即会装载（可能需一次确认）。禁止用 shell/read/write 等代替专用工具的职责。",
    );
    for (name, desc) in LAZY_INDEX {
        if !active.contains(name) {
            out.push_str(&format!("\n- {name}: {desc}"));
        }
    }
    out
}

fn advertised_rig_for_session_with_policy(
    policy: &dyn PermissionPolicy,
    kind: &str,
    allow_tools: bool,
    cwd: &Path,
    session_tools: &std::collections::HashSet<String>,
    shell_timeout: ShellTimeoutSettings,
    task_id: Option<&str>,
) -> Vec<DynamicTool> {
    let all = advertised_rig_for_at(policy, Some(cwd), shell_timeout, task_id);
    let mut tools: Vec<DynamicTool> = all
        .into_iter()
        .filter(|tool| {
            let name = tool.name().as_str();
            ALWAYS_ON_TOOLS.contains(&name) || session_tools.contains(name)
        })
        .collect();
    if kind == "foreground" {
        tools.retain(|tool| tool.name().as_str() == "rumi_task");
    }
    if !allow_tools {
        tools.retain(|tool| session_tools.contains(tool.name().as_str()));
    }
    tools
}

fn rmcp_tools_for(tools: &[Box<dyn Tool>], policy: &dyn PermissionPolicy) -> Vec<McpTool> {
    tools
        .iter()
        .filter(|tool| cli_name_ok(tool.name()) && policy.allow(tool.name()))
        .map(|tool| {
            let schema = match tool.parameters() {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            McpTool::new_with_raw(tool.name(), Some(tool.description().into()), schema)
        })
        .collect()
}

fn rig_tools_for(
    tools: &[Box<dyn Tool>],
    policy: &dyn PermissionPolicy,
    task_id: Option<&str>,
) -> Vec<DynamicTool> {
    tools
        .iter()
        .filter(|tool| cli_name_ok(tool.name()) && policy.allow(tool.name()))
        .filter_map(|tool| {
            let name = ToolName::new(tool.name()).ok()?;
            let description = tool.description().to_string();
            let parameters = tool.parameters();
            let tool_name = tool.name().to_string();
            let task_id = task_id.map(str::to_string);
            Some(DynamicTool::new_with_context(
                name,
                description,
                parameters,
                move |_context, arguments| {
                    let name = tool_name.clone();
                    let task_id = task_id.clone();
                    Box::pin(async move {
                        let reply =
                            invoke_builtin_async_task(&name, &arguments, task_id.as_deref()).await;
                        if reply.result_type == "failure" {
                            Err(ToolExecutionError::other(reply.text))
                        } else {
                            Ok(ToolOutput::text(reply.text))
                        }
                    })
                },
            ))
        })
        .collect()
}

fn coding_tools_for(
    policy: &dyn PermissionPolicy,
    cwd: Option<&Path>,
    shell_timeout: ShellTimeoutSettings,
) -> Vec<DynamicTool> {
    let mut tools = Vec::new();
    let root = coding_root();
    let seen = rig_tools::Seen::default();
    push_coding_tool(
        &mut tools,
        rig_tools::Read {
            root: root.clone(),
            seen: seen.clone(),
        },
        policy,
        shell_timeout,
    );
    push_coding_tool(
        &mut tools,
        rig_tools::Write {
            root: root.clone(),
            seen: seen.clone(),
        },
        policy,
        shell_timeout,
    );
    push_coding_tool(
        &mut tools,
        rig_tools::Edit {
            root: root.clone(),
            seen,
        },
        policy,
        shell_timeout,
    );
    push_coding_tool(
        &mut tools,
        rig_tools::Search { root: root.clone() },
        policy,
        shell_timeout,
    );
    push_coding_tool(
        &mut tools,
        list::BoundedList { root },
        policy,
        shell_timeout,
    );
    let mut shell = rig_tools::Shell::default();
    if let Some(cwd) = cwd {
        shell.launcher.cwd = Some(cwd.to_path_buf());
    }
    push_coding_tool(&mut tools, shell, policy, shell_timeout);
    tools
}

fn coding_root() -> rig_tools::workspace::Root {
    let mut root = rig_tools::workspace::Root::default();
    if let Ok(cwd) = std::env::current_dir() {
        root.base = Some(cwd);
        root.confine = true;
    }
    root
}

fn push_coding_tool<T>(
    dst: &mut Vec<DynamicTool>,
    tool: T,
    policy: &dyn PermissionPolicy,
    shell_timeout: ShellTimeoutSettings,
) where
    T: RigTool + Send + Sync + 'static,
{
    if !cli_name_ok(T::NAME) || !policy.allow(T::NAME) {
        return;
    }
    let Ok(name) = ToolName::new(T::NAME) else {
        return;
    };
    let adapter = Arc::new(ToolAdapter::new(tool));
    let description = if T::NAME == "shell" {
        shell_tool_description(shell_timeout)
    } else {
        adapter.tool().description()
    };
    let parameters = adapter.tool().parameters();
    let annotations = adapter.tool().annotations();
    let tool =
        DynamicTool::new_with_context(name, description, parameters, move |context, args| {
            let adapter = Arc::clone(&adapter);
            Box::pin(async move {
                if T::NAME == "shell" {
                    let args = apply_shell_timeout(
                        args,
                        shell_timeout.default_secs,
                        shell_timeout.max_secs,
                    );
                    let request = json!({"toolName": "shell", "arguments": args});
                    if let Some(denial) =
                        crate::security::perm::reply(&current_policy(), &request).denial
                    {
                        return Err(ToolExecutionError::refused(denial));
                    }
                    return adapter
                        .run_with(context, request["arguments"].clone())
                        .await;
                }
                adapter.run_with(context, args).await
            })
        })
        .with_annotations(annotations);
    dst.push(tool);
}

fn shell_tool_description(timeout: ShellTimeoutSettings) -> String {
    format!(
        "Run shell commands in the local workspace. Default timeout is {}s; pass timeout_secs for longer commands (max {}s).",
        timeout.default_secs, timeout.max_secs
    )
}

pub(crate) fn apply_shell_timeout(args: Value, default_secs: u64, max_secs: u64) -> Value {
    let mut args = match args {
        Value::Object(map) => Value::Object(map),
        other => return other,
    };
    let Value::Object(map) = &mut args else {
        return args;
    };
    let parsed = map
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0);
    let timeout = parsed.unwrap_or(default_secs).min(max_secs.max(1));
    map.insert("timeout_secs".into(), Value::from(timeout));
    args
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
        let rmcp = self.rmcp_result();
        let mut result = json!({
            "textResultForLlm": self.text,
            "resultType": self.result_type,
            "isError": rmcp.is_error.unwrap_or(false),
            "content": rmcp.content,
        });
        if let Some(err) = &self.error {
            result["error"] = Value::String(err.clone());
        }
        result
    }

    fn rmcp_result(&self) -> CallToolResult {
        if self.result_type == "failure" {
            CallToolResult::error(vec![ContentBlock::text(self.text.clone())])
        } else {
            CallToolResult::success(vec![ContentBlock::text(self.text.clone())])
        }
    }
}

/// LLM CLI: `/^[a-zA-Z0-9_-]+$/`. Anything else fails the whole `session.create`.
fn cli_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 按策略执行一个已注册工具。未知工具和拒绝都不调用 `call`。`task_ctx` 是当前会话绑定的任务 id。
pub fn invoke(
    reg: &Registry,
    policy: &dyn PermissionPolicy,
    name: &str,
    args: &Value,
    task_ctx: Option<&str>,
) -> ToolReply {
    if !policy.allow(name) {
        return ToolReply::failure(format!("工具未获授权: {name}"));
    }
    let Some(tool) = reg.get(name) else {
        return ToolReply::failure(format!("未知工具: {name}"));
    };
    match tool.call_task(args, task_ctx) {
        Ok(value) => ToolReply::success(text_of(value)),
        Err(err) => ToolReply::failure(err),
    }
}

fn invoke_builtin(name: &str, args: &Value, task_ctx: Option<&str>) -> ToolReply {
    invoke(&core_builtin(), &current_policy(), name, args, task_ctx)
}

async fn invoke_builtin_async_task(
    name: &str,
    args: &Value,
    task_ctx: Option<&str>,
) -> ToolReply {
    if !current_policy().allow(name) {
        return ToolReply::failure(format!("工具未获授权: {name}"));
    }
    let result = match name {
        "rumi_aide" => aide::call_async_task(args, task_ctx).await,
        "rumi_bot" => bot::call_async_task(args, task_ctx).await,
        "rumi_devices" => devices::call_async(args).await,
        "rumi_task" => task::call_async(args).await,
        "rumi_cron" => cron::call_async(args).await,
        "rumi_reach" => reach::call_async(args).await,
        _ => return invoke_builtin(name, args, task_ctx),
    };
    match result {
        Ok(value) => ToolReply::success(text_of(value)),
        Err(error) => ToolReply::failure(error),
    }
}

pub(crate) fn run_async_in_new_thread<F, Fut, T>(
    runtime_create_failure: &'static str,
    thread_join_failure: &'static str,
    make_future: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
    T: Send + 'static,
{
    thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("{runtime_create_failure}：{error}"))?
            .block_on(make_future())
    })
    .join()
    .map_err(|_| thread_join_failure.to_string())?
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
        "result": invoke_builtin(name, &args, session_task(sid).as_deref()).wire(),
    })))
}

/// 协议 v2：`tool.call` 的 JSON-RPC `result`。失败也走 result，不走 JSON-RPC error。
pub fn tool_call_result(params: &Value) -> Value {
    let name = params.get("toolName").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    // v2 不保证带 sessionId；best-effort 查任务上下文，查不到就 fail open。
    let task_ctx = params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(session_task);
    json!({ "result": invoke_builtin(name, &args, task_ctx.as_deref()).wire() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    struct Dummy;

    impl Tool for Dummy {
        fn name(&self) -> &'static str {
            "rumi_dummy"
        }
        fn description(&self) -> &'static str {
            "dummy tool"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object","properties":{"name":{"type":"string"}}})
        }
        fn call(&self, _args: &Value) -> Result<Value, String> {
            Ok(Value::String("ok".into()))
        }
    }

    #[test]
    fn advertised_rmcp_uses_mcp_tool_shape() {
        let mut reg = Registry::new();
        assert!(reg.register(Dummy));
        let tools = rmcp_tools_for(&reg.tools, &crate::security::perm::Policy::AllowAll);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "rumi_dummy");
        assert_eq!(tools[0].description.as_deref(), Some("dummy tool"));
        assert!(tools[0].input_schema.contains_key("type"));
    }

    #[test]
    fn wire_carries_rmcp_error_flag() {
        let ok = ToolReply::success("ok").wire();
        assert_eq!(ok["isError"], Value::Bool(false));
        let err = ToolReply::failure("no").wire();
        assert_eq!(err["isError"], Value::Bool(true));
        assert!(err["content"].is_array());
    }

    #[test]
    fn advertised_rig_uses_allowed_tool_name() {
        let mut reg = Registry::new();
        assert!(reg.register(Dummy));
        let tools = rig_tools_for(&reg.tools, &crate::security::perm::Policy::AllowAll, None);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "rumi_dummy");
    }

    #[test]
    fn advertised_rig_includes_official_coding_tools() {
        let tools = advertised_rig_for_at(
            &crate::security::perm::Policy::AllowAll,
            None,
            default_shell_timeout(),
            None,
        );
        let names: HashSet<_> = tools.iter().map(|tool| tool.name().to_string()).collect();
        for name in [
            "read",
            "write",
            "edit",
            "search",
            "list",
            "shell",
            "rumi_aide",
            "rumi_bot",
            "rumi_cron",
        ] {
            assert!(names.contains(name), "missing tool: {name}");
        }
    }

    #[test]
    fn coding_tools_follow_allowlist() {
        let policy = crate::security::perm::Policy::AllowList {
            patterns: vec!["read".into(), "search".into()],
        };
        let tools = coding_tools_for(&policy, None, default_shell_timeout());
        let names: HashSet<_> = tools.iter().map(|tool| tool.name().to_string()).collect();
        assert!(names.contains("read"));
        assert!(names.contains("search"));
        assert!(!names.contains("write"));
        assert!(!names.contains("edit"));
        assert!(!names.contains("list"));
        assert!(!names.contains("shell"));
    }

    #[test]
    fn advertised_core_tools_match_single_responsibility_set() {
        let advertised = advertised_for(&crate::security::perm::Policy::AllowAll);
        let names: HashSet<_> = advertised
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        let expected = HashSet::from([
            "rumi_devices",
            "rumi_reach",
            "rumi_bot",
            "rumi_task",
            "rumi_cron",
            "rumi_plan",
            "rumi_note",
            "rumi_aide",
        ]);
        assert_eq!(names, expected);
        assert!(!names.contains("rumi_tailscale"));
        assert!(!names.contains("rumi_echo"));
    }

    #[test]
    fn advertised_core_tools_are_invokable_in_same_path() {
        let registry = core_builtin();
        let advertised = advertised_for(&crate::security::perm::Policy::AllowAll);
        let names: Vec<_> = advertised
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert!(!names.is_empty());
        for name in names {
            assert!(registry.get(name).is_some(), "{name} not registered");
            let reply = invoke(
                &registry,
                &crate::security::perm::Policy::AllowAll,
                name,
                &Value::Object(Default::default()),
                None,
            );
            assert!(
                !reply.text.contains("未知工具"),
                "advertised tool is not invokable: {name}"
            );
        }
    }

    #[test]
    fn advertised_rig_defaults_include_aide() {
        let names: HashSet<_> = advertised_rig_for_at(
            &crate::security::perm::Policy::AllowAll,
            None,
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(names.contains("rumi_devices"));
        assert!(names.contains("rumi_reach"));
        assert!(names.contains("rumi_bot"));
        assert!(names.contains("rumi_task"));
        assert!(names.contains("rumi_task"));
        assert!(names.contains("rumi_cron"));
        assert!(names.contains("rumi_plan"));
        assert!(names.contains("rumi_aide"));
    }

    #[test]
    fn tool_exists_distinguishes_known_and_removed_tools() {
        assert!(tool_exists_in_system("rumi_aide"));
        assert!(tool_exists_in_system("rumi_task"));
        assert!(tool_exists_in_system("rumi_bot"));
        assert!(tool_exists_in_system("rumi_cron"));
        assert!(tool_exists_in_system("rumi_plan"));
        assert!(tool_exists_in_system("rumi_note"));
        assert!(tool_exists_in_system("read"));
        assert!(tool_exists_in_system("shell"));
        assert!(!tool_exists_in_system("rumi_echo"));
        assert!(!tool_exists_in_system("fictional_tool"));
    }

    #[test]
    fn session_modes_follow_allow_tools_and_session_authorization() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        // 未装载任何懒加载工具：初始广告集只有必载核心。
        let enabled: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "chat",
            true,
            cwd,
            &HashSet::new(),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(enabled.contains("rumi_task"));
        assert!(enabled.contains("rumi_plan"));
        assert!(enabled.contains("rumi_note"));
        assert!(!enabled.contains("rumi_aide"));
        assert!(!enabled.contains("rumi_bot"));
        assert!(!enabled.contains("shell"));
        // 会话装载后，对应懒加载工具进广告集，其余保持未装载。
        let loaded: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "chat",
            true,
            cwd,
            &HashSet::from(["rumi_aide".to_string(), "shell".to_string()]),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(loaded.contains("rumi_aide"));
        assert!(loaded.contains("shell"));
        assert!(loaded.contains("rumi_note"));
        assert!(!loaded.contains("rumi_bot"));
        let bot: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "bot",
            true,
            cwd,
            &HashSet::new(),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(!bot.contains("rumi_aide"));
        assert!(!bot.contains("rumi_bot"));
        assert!(!bot.contains("shell"));
        assert!(bot.contains("rumi_plan"));
        let foreground: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "foreground",
            true,
            cwd,
            &HashSet::new(),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(foreground.contains("rumi_task"));
        assert!(!foreground.contains("shell"));
        assert!(!foreground.contains("write"));
        assert!(!foreground.contains("edit"));
        assert!(!foreground.contains("rumi_plan"));
        let disabled: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "foreground",
            false,
            cwd,
            &HashSet::new(),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(!disabled.contains("rumi_aide"));
        assert!(!disabled.contains("shell"));
        let session_only: HashSet<_> = advertised_rig_for_session_with_policy(
            &crate::security::perm::Policy::AllowAll,
            "chat",
            false,
            cwd,
            &HashSet::from(["rumi_aide".to_string()]),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(session_only.contains("rumi_aide"));
        assert!(!session_only.contains("shell"));
    }

    #[test]
    fn session_listing_respects_explicit_policy_allowlist() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let policy = crate::security::perm::Policy::AllowList {
            patterns: vec!["read".into(), "rumi_aide".into()],
        };
        // allowlist 放行不等于装载：未进会话的工具仍不出现在广告集。
        let names: HashSet<_> = advertised_rig_for_session_with_policy(
            &policy,
            "chat",
            true,
            cwd,
            &HashSet::new(),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(!names.contains("rumi_aide"));
        assert!(!names.contains("read"));
        assert!(!names.contains("rumi_task"));
        assert!(!names.contains("shell"));
        // 装载后 allowlist 仍生效：名单内的出现，名单外的（rumi_bot）被挡掉。
        let names: HashSet<_> = advertised_rig_for_session_with_policy(
            &policy,
            "chat",
            true,
            cwd,
            &HashSet::from([
                "read".to_string(),
                "rumi_aide".to_string(),
                "rumi_bot".to_string(),
            ]),
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
        assert!(names.contains("rumi_aide"));
        assert!(names.contains("read"));
        assert!(!names.contains("rumi_bot"));
    }

    #[test]
    fn lazy_index_section_hides_loaded_tools() {
        let all = lazy_index_section(&HashSet::new());
        assert!(all.contains("- rumi_aide:"));
        assert!(all.contains("- shell:"));
        let section = lazy_index_section(&HashSet::from([
            "shell".to_string(),
            "rumi_aide".to_string(),
        ]));
        assert!(!section.contains("- shell:"));
        assert!(!section.contains("- rumi_aide:"));
        assert!(section.contains("- rumi_bot:"));
    }

    #[tokio::test]
    async fn shell_runs_in_session_directory_and_obeys_hard_denials() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let shell = coding_tools_for(
            &crate::security::perm::Policy::AllowAll,
            Some(&cwd),
            default_shell_timeout(),
        )
        .into_iter()
        .find(|tool| tool.name().as_str() == "shell")
        .unwrap();
        let output = shell.run(json!({"command": "pwd"})).await.unwrap();
        assert!(output.as_text().unwrap().contains(cwd.to_str().unwrap()));
        let error = shell
            .run(json!({"command": "printf 'unterminated"}))
            .await
            .unwrap_err();
        assert!(error.message().contains("引号或转义不完整"), "{error:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_async_in_new_thread_does_not_panic_inside_multi_thread_runtime_worker() {
        let result = tokio::task::spawn(async {
            run_async_in_new_thread("运行时创建失败", "线程异常退出", || async {
                Ok::<_, String>(1)
            })
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_async_in_new_thread_does_not_panic_inside_current_thread_runtime_worker() {
        let result = tokio::task::spawn(async {
            run_async_in_new_thread("运行时创建失败", "线程异常退出", || async {
                Ok::<_, String>(1)
            })
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rig_tool_dispatch_uses_async_path_for_rumi_task() {
        let tool = advertised_rig_for_at(
            &crate::security::perm::Policy::AllowAll,
            None,
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .find(|tool| tool.name().as_str() == "rumi_task")
        .unwrap();
        let result =
            tokio::task::spawn(async move { tool.run(json!({"action":"fictional-action"})).await })
                .await
                .unwrap();
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rig_tool_dispatch_uses_async_path_for_rumi_devices() {
        let tool = advertised_rig_for_at(
            &crate::security::perm::Policy::AllowAll,
            None,
            default_shell_timeout(),
            None,
        )
        .into_iter()
        .find(|tool| tool.name().as_str() == "rumi_devices")
        .unwrap();
        let result = tokio::task::spawn(async move {
            tool.run(json!({"action":"ping","target":"fictional-target"}))
                .await
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn default_tools_respect_permission_allowlist() {
        let policy = crate::security::perm::Policy::AllowList {
            patterns: vec!["read".into()],
        };
        let names: HashSet<_> = advertised_rig_for_at(
            &policy, None, default_shell_timeout(), None
        )
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert!(names.contains("read"));
        assert!(!names.contains("shell"));
        assert!(!names.contains("rumi_aide"));
    }

    #[test]
    fn apply_shell_timeout_fills_and_caps() {
        assert_eq!(
            apply_shell_timeout(json!({"command":"pwd"}), 60, 600),
            json!({"command":"pwd","timeout_secs":60})
        );
        assert_eq!(
            apply_shell_timeout(json!({"command":"pwd","timeout_secs":120}), 60, 600),
            json!({"command":"pwd","timeout_secs":120})
        );
        assert_eq!(
            apply_shell_timeout(json!({"command":"pwd","timeout_secs":9999}), 60, 600),
            json!({"command":"pwd","timeout_secs":600})
        );
        assert_eq!(
            apply_shell_timeout(json!({"command":"pwd","timeout_secs":0}), 60, 600),
            json!({"command":"pwd","timeout_secs":60})
        );
        assert_eq!(
            apply_shell_timeout(json!({"command":"pwd","timeout_secs":null}), 60, 600),
            json!({"command":"pwd","timeout_secs":60})
        );
    }

    #[test]
    fn session_task_registry_blocks_bot_send_via_tool_call_result() {
        let sid = format!("sid-{}", rumi_core::protocol::nid());
        register_session_task(&sid, "task-guard-1");
        assert_eq!(session_task(&sid).as_deref(), Some("task-guard-1"));

        let res = tool_call_result(&json!({
            "sessionId": sid,
            "toolName": "rumi_bot",
            "arguments": {
                "action": "send",
                "from_bot": "alpha",
                "to_bot": "beta",
                "text": "hello"
            }
        }));
        assert_eq!(res["result"]["resultType"], "failure");
        assert!(res["result"]["textResultForLlm"]
            .as_str()
            .unwrap_or("")
            .contains("rumi_task.continue"));

        unregister_session_task(&sid);
        assert_eq!(session_task(&sid), None);
    }

    fn default_shell_timeout() -> ShellTimeoutSettings {
        crate::agent::brakes::BrakeSettings::default().shell_timeout()
    }
}
