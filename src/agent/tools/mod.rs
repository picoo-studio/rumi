//! 本地自定义工具。工作台在这里加工具，不必分叉 LLM CLI。
//!
//! `session.create` 带上 [`advertised`]。CLI 回调 `external_tool.requested`
//! 时在这里执行，再由 无界面执行协议回
//! `session.tools.handlePendingToolCall`。
//!
//! 每次调用先问 [`crate::security::perm::PermissionPolicy`]（`rumi.config.json` 的 `permissions` 节）。
//! 未配置时按 lane 默认策略放行。名单里没有的工具不进 `session.create`，也不执行。

pub(crate) mod executor;
pub(crate) mod hub_link;
pub(crate) mod skill;
pub(crate) mod task_read;
pub(crate) mod note;
pub(crate) mod cron;
pub(crate) mod reach;
mod search;
pub(crate) mod task;

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::{collections::HashMap, future::Future, thread};

use rig_core::message::ToolName;
use rig_core::serve::adapters::ToolAdapter;
use rig_core::tool::{DynamicTool, Tool as RigTool, ToolExecutionError, ToolOutput};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{json, Value};

use crate::agent::shell_timeout::ShellTimeoutSettings;
use crate::prompts::tools::workspace as workspace_prompt;
use crate::security::perm::{Lane, PermissionPolicy};

/// 一个本地工具。`name` 用 `rumi_` 前缀，避免和 LLM 内置工具撞名。
/// CLI 只接受 `^[a-zA-Z0-9_-]+$`；点号会让整次 `session.create` 失败。
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> String;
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
        self.tools
            .iter()
            .filter(|tool| cli_name_ok(tool.name()) && policy.allow(tool.name()))
            .map(|tool| headless_definition(tool.name(), &tool.description(), tool.parameters()))
            .collect()
    }
}

fn headless_definition(name: &str, description: &str, parameters: Value) -> Value {
    let parameters = match parameters {
        Value::Object(_) => parameters,
        _ => Value::Object(serde_json::Map::new()),
    };
    Value::Object(serde_json::Map::from_iter([
        ("name".into(), name.into()),
        ("description".into(), description.into()),
        ("parameters".into(), parameters),
    ]))
}

fn core_builtin() -> Registry {
    let mut reg = Registry::new();
    reg.register(task::Task);
    reg.register(note::Note);
    reg.register(cron::Cron);
    reg.register(skill::Skill);
    reg.register(reach::Reach);
    reg
}

fn current_policy(lane: Lane) -> crate::security::perm::Policy {
    crate::security::perm::load(crate::data_dir(), lane)
}

const CODING_TOOL_NAMES: [&str; 5] = ["read", "write", "edit", "search", "shell"];

/// 会话 lane 的硬边界：只留看、记、派、管这几件内置工具。
/// `rumi.config.json` 的 session.allow 只能在这组里再收窄，不能把文件读写、搜索、
/// 命令执行或别的工具放回会话；任务 lane 不受这组限制。
const SESSION_LANE_TOOLS: [&str; 6] = [
    "rumi_task",
    "rumi_note",
    "rumi_cron",
    "rumi_skill",
    "rumi_executor",
    "rumi_reach",
];

pub(crate) fn session_lane_tool_allowed(name: &str) -> bool {
    SESSION_LANE_TOOLS.contains(&name)
}

fn session_lane_denial(name: &str) -> String {
    format!(
        "会话不提供工具 {name}：读本地文件或日志、查代码、跑命令、调用外部工具，请用 rumi_task create 建卡交给后台执行器"
    )
}

pub(crate) fn tool_exists_in_system(name: &str) -> bool {
    if CODING_TOOL_NAMES.contains(&name) || name == executor::NAME {
        return true;
    }
    let reg = core_builtin();
    reg.get(name).is_some()
}

/// `job_id` 用来认「这一轮被让位后只读」：写入权已转任务卡，写文件类工具一律拒绝。
pub(crate) fn advertised_rig_for_session(
    opts: &crate::agent::llm::Opts,
    shell_timeout: ShellTimeoutSettings,
    policy: &dyn PermissionPolicy,
) -> Vec<DynamicTool> {
    let mut tools = advertised_rig_for_session_with_policy(
        policy,
        opts.kind,
        opts.allow_tools,
        &opts.cwd,
        shell_timeout,
        opts.task_id.as_deref(),
        opts.source_job_id.as_deref(),
    );
    if let Some(access) = task_read::Access::for_turn(opts) {
        // 点名对话且主人身份时，rumi_executor 另带 prepare_action（回调存在即已授权准备草稿）。
        if policy.allow(executor::NAME) || opts.executor_action_prepare.is_some() {
            tools.push(executor::rig(opts.executor_action_prepare.clone()));
        }
        if policy.allow(task_read::NAME) {
            tools.retain(|tool| tool.name().as_str() != task_read::NAME);
            tools.push(task_read::rig(access, opts.task_id.clone()));
        }
    }
    tools
}

#[cfg(test)]
#[test]
fn task_reads_are_only_advertised_in_permitted_interactive_turns() {
    use crate::security::perm::Policy;
    let mut opts = crate::agent::llm::Opts::for_test();
    opts.asker = "alice".into();
    opts.history_key = "room".into();
    opts.allow_tools = true;
    let advertised = |opts: &crate::agent::llm::Opts, policy: &Policy| {
        advertised_rig_for_session(opts, ShellTimeoutSettings::default(), policy)
            .iter()
            .any(|tool| tool.name().as_str() == executor::NAME)
    };
    let deny = Policy::AllowList {
        patterns: vec!["rumi_task".into()],
        shell: Vec::new(),
    };
    let allow = Policy::AllowList {
        patterns: vec!["rumi_task".into(), "rumi_executor".into()],
        shell: Vec::new(),
    };
    for kind in ["chat", "foreground"] {
        opts.kind = kind;
        assert!(advertised(&opts, &Policy::AllowAll));
        assert!(advertised(&opts, &allow));
        assert!(!advertised(&opts, &deny));
    }
    for kind in ["workspace", "continue"] {
        opts.kind = kind;
        assert!(!advertised(&opts, &Policy::AllowAll));
    }
    assert!(!advertised_for(&Policy::AllowAll, Lane::Task)
        .iter()
        .any(|tool| tool["name"] == executor::NAME));
}

/// 用给定策略生成 `session.create` 的 `tools` 数组。会话 lane 同样只留硬边界内的工具，
/// `rumi_reach` 换成不带 ssh 的会话版。
pub fn advertised_for(policy: &dyn PermissionPolicy, lane: Lane) -> Vec<Value> {
    let mut tools = core_builtin().definitions(policy);
    if lane == Lane::Session {
        tools.retain(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(session_lane_tool_allowed)
        });
        for tool in &mut tools {
            if tool["name"] == reach::NAME {
                tool["description"] = Value::String(reach::session_description());
                tool["parameters"] = reach::session_parameters();
            }
        }
    }
    tools
}

fn advertised_rig_for_at(
    policy: &dyn PermissionPolicy,
    cwd: Option<&Path>,
    shell_timeout: ShellTimeoutSettings,
    task_id: Option<&str>,
    job_id: Option<&str>,
    lane: Lane,
) -> Vec<DynamicTool> {
    let mut tools = rig_tools_for(&core_builtin().tools, policy, task_id, lane);
    // 会话 lane 不给 read/write/edit/search/shell，配置放开也不给。
    if lane != Lane::Session {
        tools.extend(coding_tools_for(policy, cwd, shell_timeout, job_id, lane));
    }
    tools
}

/// 会话和任务使用各自的权限配置。
pub(crate) fn is_session_lane(kind: &str) -> bool {
    Lane::for_turn(kind) == Lane::Session
}

fn advertised_rig_for_session_with_policy(
    policy: &dyn PermissionPolicy,
    kind: &str,
    allow_tools: bool,
    cwd: &Path,
    shell_timeout: ShellTimeoutSettings,
    task_id: Option<&str>,
    job_id: Option<&str>,
) -> Vec<DynamicTool> {
    if !allow_tools {
        return Vec::new();
    }
    let lane = Lane::for_turn(kind);
    let tools = advertised_rig_for_at(policy, Some(cwd), shell_timeout, task_id, job_id, lane);
    tools
}

#[cfg(test)]
#[test]
fn rig_conversation_uses_configured_permissions() {
    let names = |kind, policy: &crate::security::perm::Policy| {
        advertised_rig_for_session_with_policy(
            policy,
            kind,
            true,
            Path::new("."),
            ShellTimeoutSettings::default(),
            None,
            None,
        )
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect::<std::collections::BTreeSet<_>>()
    };
    let configured = crate::security::perm::Policy::AllowList {
        patterns: ["rumi_note", "edit"].map(str::to_owned).into(),
        shell: Vec::new(),
    };
    // 会话 lane 硬边界：配置放开 edit 也不给写文件。
    for kind in ["chat", "foreground"] {
        assert_eq!(
            names(kind, &configured),
            ["rumi_note"].map(str::to_owned).into()
        );
    }
    let all = crate::security::perm::Policy::AllowAll;
    let task = names("workspace", &all);
    assert!(task.contains("write") && task.contains("shell"));
    let legacy_list_only = crate::security::perm::Policy::AllowList {
        patterns: vec!["list".into()],
        shell: Vec::new(),
    };
    assert!(names("workspace", &legacy_list_only).is_empty());
}

#[cfg(test)]
#[test]
fn session_lane_needs_explicit_permission_to_browse_source() {
    let names = |kind, policy: &dyn PermissionPolicy| {
        advertised_rig_for_session_with_policy(
            policy,
            kind,
            true,
            Path::new("."),
            ShellTimeoutSettings::default(),
            None,
            None,
        )
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect::<std::collections::BTreeSet<_>>()
    };
    let empty = std::env::temp_dir().join(format!(
        "rumi-tool-session-default-{}-{}",
        std::process::id(),
        rumi_core::protocol::nid()
    ));
    std::fs::create_dir_all(&empty).unwrap();
    let default = crate::security::perm::load(Some(&empty), Lane::Session);
    let task_default = crate::security::perm::load(Some(&empty), Lane::Task);
    std::fs::remove_dir_all(&empty).unwrap();
    for kind in ["chat", "foreground"] {
        let session = names(kind, &default);
        assert!(
            !session.contains("read"),
            "{kind} 默认不该读源码：{session:?}"
        );
        assert!(
            !session.contains("search"),
            "{kind} 默认不该翻源码：{session:?}"
        );
        assert!(session.contains("rumi_task"));
        let allowed = names(kind, &crate::security::perm::Policy::AllowAll);
        assert!(
            !allowed.contains("read") && !allowed.contains("search"),
            "{kind} 即使全放行也不给会话源码工具：{allowed:?}"
        );
    }
    let task = names("workspace", &task_default);
    assert!(task.contains("read") && task.contains("search"));
}

#[cfg(test)]
#[test]
fn session_lane_shell_rules_advertise_shell_and_skill_reading() {
    let dir = std::env::temp_dir().join(format!(
        "rumi-tool-shell-rules-{}-{}",
        std::process::id(),
        rumi_core::protocol::nid()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(crate::config::CONFIG_FILE),
        r#"{"permissions":{"session":{"allow":["read","rumi_skill"],"shell":["dws"]}}}"#,
    )
    .unwrap();
    let policy = crate::security::perm::load(Some(&dir), Lane::Session);
    let names: Vec<_> = advertised_rig_for_session_with_policy(
        &policy,
        "chat",
        true,
        Path::new("."),
        ShellTimeoutSettings::default(),
        None,
        None,
    )
    .iter()
    .map(|tool| tool.name().as_str().to_string())
    .collect();
    std::fs::remove_dir_all(dir).unwrap();
    // 会话 lane 硬边界：shell 命令规则也不把 shell 放回会话。
    assert!(!names.iter().any(|name| name == "shell"), "{names:?}");
    assert!(names.iter().any(|name| name == "read") == false, "{names:?}");
    assert!(names.iter().any(|name| name == "rumi_skill"), "{names:?}");
    assert!(!names.iter().any(|name| name == "write"), "{names:?}");
}

#[cfg(test)]
#[test]
fn channel_tools_are_not_advertised_or_callable_as_builtins() {
    let policy = crate::security::perm::Policy::AllowAll;
    let workerone = advertised_for(&policy, Lane::Task);
    let rig = advertised_rig_for_session_with_policy(
        &policy,
        "workspace",
        true,
        Path::new("."),
        ShellTimeoutSettings::default(),
        None,
        None,
    );
    let common = [
        "rumi_task",
        "rumi_note",
        "rumi_cron",
        "rumi_skill",
        "rumi_reach",
    ];
    assert_eq!(workerone.len(), common.len());
    for name in common {
        assert!(workerone.iter().any(|tool| tool["name"] == name), "{name}");
        assert!(
            rig.iter().any(|tool| tool.name().as_str() == name),
            "{name}"
        );
    }
    let registry = core_builtin();
    for name in [
        "list",
        "rumi_plan",
        "rumi_task_find",
        "rumi_task_control",
        "rumi_task_store",
    ] {
        assert!(!rig.iter().any(|tool| tool.name().as_str() == name));
        assert!(!tool_exists_in_system(name));
        let reply = invoke(&registry, &policy, name, &json!({}), None);
        assert_eq!(reply.result_type, "failure");
        assert_eq!(reply.text, format!("未知工具: {name}"));
    }
}

#[cfg(test)]
#[test]
fn task_action_catalog_is_the_only_definition_on_both_bridges() {
    let policy = crate::security::perm::Policy::AllowList {
        patterns: vec!["rumi_task".to_owned()],
        shell: Vec::new(),
    };
    let workerone = advertised_for(&policy, Lane::Task);
    let rig = rig_tools_for(&core_builtin().tools, &policy, None, Lane::Task);
    assert_eq!(workerone.len(), 1);
    assert_eq!(rig.len(), 1);
    assert_eq!(workerone[0]["name"], "rumi_task");
    assert_eq!(rig[0].name().as_str(), "rumi_task");
    let schema = &workerone[0]["parameters"];
    assert_eq!(&rig[0].definition().parameters, schema);
    assert!(
        crate::security::perm::reply(&policy, &json!({"toolName": "rumi_task"}))
            .denial
            .is_none()
    );
    let fields = &schema["properties"];
    // 名单唯一来源是 task.rs 的 ACTION_CATALOG，动作面由 task.allow 派生；这里只核对派生一致。
    assert_eq!(
        fields["action"]["enum"],
        json!(task::default_advertised_names())
    );
    assert!(fields["dispatch"]["properties"]["output"]["properties"]
        .get("store_session")
        .is_none());
    for field in ["from", "to", "priority", "resources"] {
        assert!(fields.get(field).is_none(), "{field} is legacy-only");
    }
    let bytes = schema.to_string().len();
    // 动作面默认全开（整个 ACTION_CATALOG 都广告），schema 比旧的最小展示面大；
    // 预算放宽到 2800，仍守住默认 schema 的量级。
    assert!(bytes <= 2_800, "task schema exceeds 2800 bytes: {bytes}");
}

#[cfg(test)]
#[test]
fn rig_tool_lists_use_the_configured_lane_whitelist() {
    let dir = std::env::temp_dir().join(format!(
        "rumi-tool-lanes-{}-{}",
        std::process::id(),
        rumi_core::protocol::nid()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(crate::config::CONFIG_FILE),
        r#"{"permissions":{
            "session":{"allow":["read","search","rumi_task","rumi_note","write"]},
            "task":{"allow":["search","shell"]}
        }}"#,
    )
    .unwrap();
    let names = |kind| {
        let policy = crate::security::perm::load(Some(&dir), Lane::for_turn(kind));
        let mut names: Vec<_> = advertised_rig_for_session_with_policy(
            &policy,
            kind,
            true,
            Path::new("."),
            ShellTimeoutSettings::default(),
            None,
            None,
        )
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect();
        names.sort();
        names
    };
    let results = (names("chat"), names("foreground"), names("continue"));
    std::fs::remove_dir_all(dir).unwrap();
    // 会话 lane 硬边界：read/search/write 写进 session.allow 也不生效。
    assert_eq!(results.0, ["rumi_note", "rumi_task"]);
    assert_eq!(results.1, results.0);
    assert_eq!(results.2, ["search", "shell"]);
}

fn rig_tools_for(
    tools: &[Box<dyn Tool>],
    policy: &dyn PermissionPolicy,
    task_id: Option<&str>,
    lane: Lane,
) -> Vec<DynamicTool> {
    tools
        .iter()
        .filter(|tool| cli_name_ok(tool.name()) && policy.allow(tool.name()))
        .filter(|tool| lane != Lane::Session || session_lane_tool_allowed(tool.name()))
        .filter_map(|tool| {
            let name = ToolName::new(tool.name()).ok()?;
            let session_reach = lane == Lane::Session && tool.name() == reach::NAME;
            let description = if session_reach {
                reach::session_description()
            } else {
                tool.description()
            };
            let parameters = if session_reach {
                reach::session_parameters()
            } else {
                tool.parameters()
            };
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
                        if lane == Lane::Session {
                            if !session_lane_tool_allowed(&name) {
                                return Err(ToolExecutionError::other(session_lane_denial(&name)));
                            }
                            if name == reach::NAME && reach::is_ssh_call(&arguments) {
                                return Err(ToolExecutionError::other(reach::SESSION_SSH_DENIAL));
                            }
                        }
                        let reply =
                            invoke_builtin_async(&name, &arguments, task_id.as_deref(), lane).await;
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
    job_id: Option<&str>,
    lane: Lane,
) -> Vec<DynamicTool> {
    let mut tools = Vec::new();
    let roots = coding_roots();
    let root = roots.primary.clone();
    let seen = rig_tools::Seen::default();
    let read_seen = seen.clone();
    push_multi_root_coding_tool(
        &mut tools,
        move |root| rig_tools::Read {
            root,
            seen: read_seen.clone(),
        },
        &roots,
        policy,
    );
    push_coding_tool(
        &mut tools,
        rig_tools::Write {
            root: root.clone(),
            seen: seen.clone(),
        },
        policy,
        shell_timeout,
        job_id,
        lane,
    );
    push_coding_tool(
        &mut tools,
        rig_tools::Edit {
            root: root.clone(),
            seen,
        },
        policy,
        shell_timeout,
        job_id,
        lane,
    );
    push_multi_root_coding_tool(
        &mut tools,
        |root| search::Search { root },
        &roots,
        policy,
    );
    let mut shell = rig_tools::Shell::default();
    if let Some(cwd) = cwd {
        shell.launcher.cwd = Some(cwd.to_path_buf());
    }
    push_coding_tool(&mut tools, shell, policy, shell_timeout, job_id, lane);
    tools
}

#[derive(Clone, Debug)]
struct CodingRoots {
    primary: rig_tools::workspace::Root,
    readable_roots: Vec<PathBuf>,
}

fn coding_roots() -> CodingRoots {
    coding_roots_from(std::env::current_dir().ok(), crate::data_dir())
}

fn coding_roots_from(cwd: Option<PathBuf>, data_dir: Option<&Path>) -> CodingRoots {
    let mut primary = rig_tools::workspace::Root::default();
    let mut readable_roots = Vec::new();
    let Some(cwd) = cwd.map(|path| normalize_path(path.as_path())) else {
        return CodingRoots {
            primary,
            readable_roots,
        };
    };
    primary.base = Some(cwd.clone());
    primary.confine = true;
    readable_roots.push(cwd.clone());
    for raw in crate::security::perm::coding_tool_extra_roots(data_dir) {
        if let Some(root) = resolve_coding_root(&raw, &cwd) {
            if !readable_roots.iter().any(|known| *known == root) {
                readable_roots.push(root);
            }
        }
    }
    CodingRoots {
        primary,
        readable_roots,
    }
}

fn resolve_coding_root(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME").ok()?;
        let suffix = raw.strip_prefix('~').unwrap_or_default();
        PathBuf::from(home).join(suffix.trim_start_matches('/'))
    } else {
        PathBuf::from(raw)
    };
    let absolute = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    Some(normalize_path(&absolute))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.as_os_str() != std::path::MAIN_SEPARATOR_STR {
                    let _ = normalized.pop();
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    normalized
}

fn tool_root_from_base(base: &Path) -> rig_tools::workspace::Root {
    let mut root = rig_tools::workspace::Root::default();
    root.base = Some(base.to_path_buf());
    root.confine = true;
    root
}

fn push_multi_root_coding_tool<T, F>(
    dst: &mut Vec<DynamicTool>,
    make_tool: F,
    roots: &CodingRoots,
    policy: &dyn PermissionPolicy,
) where
    T: RigTool + Send + Sync + 'static,
    F: Fn(rig_tools::workspace::Root) -> T + Send + Sync + 'static,
{
    if !cli_name_ok(T::NAME) || !policy.allow(T::NAME) {
        return;
    }
    let Ok(name) = ToolName::new(T::NAME) else {
        return;
    };
    let scope = roots.readable_roots.clone();
    let adapters: Vec<Arc<ToolAdapter<T>>> = if scope.is_empty() {
        vec![Arc::new(ToolAdapter::new(make_tool(roots.primary.clone())))]
    } else {
        scope
            .iter()
            .map(|root| Arc::new(ToolAdapter::new(make_tool(tool_root_from_base(root)))))
            .collect()
    };
    let base = adapters[0].tool();
    let description = scoped_tool_description_for_roots(&base.description(), &scope);
    let parameters = base.parameters();
    let annotations = base.annotations();
    let tool =
        DynamicTool::new_with_context(name, description, parameters, move |context, args| {
            let adapters = adapters.clone();
            let scope = scope.clone();
            Box::pin(async move {
                let mut args = args;
                let result = match select_root_for_path_arg(&mut args, &scope) {
                    Ok(index) => adapters[index].run_with(context, args).await,
                    Err(error) => Err(error),
                };
                with_outside_root_guidance(result)
            })
        })
        .with_annotations(annotations);
    dst.push(tool);
}

fn select_root_for_path_arg(
    args: &mut Value,
    roots: &[PathBuf],
) -> Result<usize, ToolExecutionError> {
    if roots.is_empty() {
        return Ok(0);
    }
    let Value::Object(map) = args else {
        return Ok(0);
    };
    let Some(path) = map.get("path").and_then(Value::as_str) else {
        return Ok(0);
    };
    let Some(path) = absolute_from_tool_path(path) else {
        return Ok(0);
    };
    for (index, root) in roots.iter().enumerate() {
        if path == *root || path.starts_with(root) {
            let relative = path.strip_prefix(root).unwrap_or(Path::new(""));
            let relative = if relative.as_os_str().is_empty() {
                ".".to_string()
            } else {
                relative.to_string_lossy().replace('\\', "/")
            };
            map.insert("path".into(), Value::String(relative));
            return Ok(index);
        }
    }
    Err(ToolExecutionError::invalid_args(format!(
        "{} is outside {}, the only directory this tool works in",
        path.display(),
        allowed_roots_label(roots)
    )))
}

pub(super) fn absolute_from_tool_path(path: &str) -> Option<PathBuf> {
    let path = path.trim();
    if path == "~" || path.starts_with("~/") {
        let home = std::env::var("HOME").ok()?;
        let suffix = path.strip_prefix('~').unwrap_or_default();
        return Some(normalize_path(
            PathBuf::from(home)
                .join(suffix.trim_start_matches('/'))
                .as_path(),
        ));
    }
    let path = PathBuf::from(path);
    path.is_absolute().then(|| normalize_path(path.as_path()))
}

fn allowed_roots_label(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("、")
}

fn push_coding_tool<T>(
    dst: &mut Vec<DynamicTool>,
    tool: T,
    policy: &dyn PermissionPolicy,
    shell_timeout: ShellTimeoutSettings,
    job_id: Option<&str>,
    lane: Lane,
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
    // 让位后这一轮只读：hub 已把写入权转给接管的任务卡，两个 job 不能改同一个 checkout。
    let yield_job = job_id.map(str::to_owned);
    let description = if T::NAME == "shell" {
        shell_tool_description(shell_timeout, lane)
    } else if matches!(T::NAME, "read" | "write" | "edit" | "search") {
        scoped_tool_description(&adapter.tool().description())
    } else {
        adapter.tool().description()
    };
    let parameters = adapter.tool().parameters();
    let annotations = adapter.tool().annotations();
    let tool =
        DynamicTool::new_with_context(name, description, parameters, move |context, args| {
            let adapter = Arc::clone(&adapter);
            let yield_job = yield_job.clone();
            Box::pin(async move {
                if matches!(T::NAME, "shell" | "write" | "edit") {
                    if let Some(card_id) = yield_job
                        .as_deref()
                        .and_then(crate::agent::followup::write_lock)
                    {
                        return Err(ToolExecutionError::refused(
                            crate::agent::followup::write_denial(&card_id),
                        ));
                    }
                }
                if T::NAME == "shell" {
                    let args =
                        normalize_shell_args(args).map_err(ToolExecutionError::invalid_args)?;
                    let args = apply_shell_timeout(
                        args,
                        shell_timeout.default_secs,
                        shell_timeout.max_secs,
                    );
                    if args
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(waits_with_sleep)
                    {
                        return Err(ToolExecutionError::refused(SHELL_WAIT_DENIAL));
                    }
                    let request = json!({"toolName": "shell", "arguments": args});
                    if let Some(denial) =
                        crate::security::perm::reply(&current_policy(lane), &request).denial
                    {
                        return Err(ToolExecutionError::refused(denial));
                    }
                    return adapter
                        .run_with(context, request["arguments"].clone())
                        .await;
                }
                let result = adapter.run_with(context, args).await;
                if matches!(T::NAME, "read" | "write" | "edit" | "search") {
                    return with_outside_root_guidance(result);
                }
                result
            })
        })
        .with_annotations(annotations);
    dst.push(tool);
}

fn with_outside_root_guidance(
    result: Result<ToolOutput, ToolExecutionError>,
) -> Result<ToolOutput, ToolExecutionError> {
    result.map_err(|error| {
        let Some(path) = outside_path_in(error.message()) else {
            return error;
        };
        let hint = if is_rumi_notes_path(path) {
            workspace_prompt::NOTES_PATH_HINT
        } else {
            workspace_prompt::OUTSIDE_ROOT_HINT
        };
        append_tool_error_hint(error, hint)
    })
}

fn outside_path_in(message: &str) -> Option<&str> {
    let (path, rest) = message.split_once(" is outside ")?;
    if !rest.contains(", the only directory this tool works in") {
        return None;
    }
    Some(path.trim().trim_matches('"').trim_matches('\''))
}

fn is_rumi_notes_path(path: &str) -> bool {
    if path == "~/.rumi/notes" || path.starts_with("~/.rumi/notes/") {
        return true;
    }
    let Ok(home) = std::env::var("HOME") else {
        return false;
    };
    let prefix = format!("{home}/.rumi/notes");
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn append_tool_error_hint(error: ToolExecutionError, hint: &str) -> ToolExecutionError {
    let original = error.message().to_string();
    let appended = format!("{original}；{hint}");
    let mut mapped = if error.is_refusal() {
        ToolExecutionError::refused(appended.clone())
    } else {
        ToolExecutionError::new(error.kind(), appended.clone())
    };
    if let Some(retryable) = error.retryable() {
        mapped = mapped.with_retryable(retryable);
    }
    if let Some(code) = error.code() {
        mapped = mapped.with_code(code.to_string());
    }
    if let Some(status) = error.http_status() {
        mapped = mapped.with_http_status(status);
    }
    if let Some(feedback) = error.model_feedback() {
        let feedback = if feedback == original {
            appended
        } else {
            format!("{feedback}；{hint}")
        };
        mapped = mapped.with_model_feedback(feedback);
    } else {
        mapped = mapped.with_model_output(error.model_output().clone());
    }
    mapped
}

/// 路径类工具只能在配置允许的根目录内操作；把目录写进描述，减少目录外试错。
fn scoped_tool_description(base: &str) -> String {
    scoped_tool_description_for_roots(
        base,
        &std::env::current_dir()
            .ok()
            .map(|path| vec![path])
            .unwrap_or_default(),
    )
}

fn scoped_tool_description_for_roots(base: &str, roots: &[PathBuf]) -> String {
    workspace_prompt::scoped_description(base, roots)
}

/// shell 只认字符串 `command`。模型常见的写法（cmd/script、argv 数组）在这里归一，
/// 仍没有可用命令时给出能照着改的报错。
pub(crate) fn normalize_shell_args(args: Value) -> Result<Value, String> {
    let Value::Object(mut map) = args else {
        return Err(workspace_prompt::SHELL_OBJECT_REQUIRED.into());
    };
    let command = ["command", "cmd", "script"]
        .iter()
        .find_map(|key| match map.get(*key) {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
            Some(Value::Array(items)) if !items.is_empty() => items
                .iter()
                .map(|item| item.as_str().map(crate::process_util::shell_word))
                .collect::<Option<Vec<_>>>()
                .map(|words| words.join(" ")),
            _ => None,
        });
    let Some(command) = command else {
        return Err(workspace_prompt::SHELL_COMMAND_REQUIRED.into());
    };
    map.remove("cmd");
    map.remove("script");
    map.insert("command".into(), Value::String(command));
    Ok(Value::Object(map))
}

fn shell_tool_description(timeout: ShellTimeoutSettings, lane: Lane) -> String {
    workspace_prompt::shell(
        timeout.default_secs,
        timeout.max_secs,
        matches!(lane, Lane::Session),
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

/// 回合内不等待：命令里以 `sleep`/`wait` 起头的段一律拒绝。
///
/// 只认命令位（段的第一个词，允许 `/bin/sleep`），引号里的 `sleep` 是普通文本。
/// 这条不做语义猜测：`sleep` 只会把墙钟花在等上，等的对象该交给下一回合或任务。
pub(crate) const SHELL_WAIT_DENIAL: &str =
    "回合内不等待：去掉 sleep/wait。需要等外部结果就结束本回合、稍后再查，或拆到下一步任务。";

pub(crate) fn waits_with_sleep(command: &str) -> bool {
    // 段首可能是 shell 保留字（`do sleep 5`、`then sleep 1`），跳过再看命令位。
    const LEADING_KEYWORDS: [&str; 9] = [
        "do", "then", "else", "elif", "if", "while", "until", "!", "time",
    ];
    for segment in shell_segments(command) {
        for word in segment.split_whitespace() {
            if matches!(word, "sleep" | "wait") || word.ends_with("/sleep") {
                return true;
            }
            if !LEADING_KEYWORDS.contains(&word) {
                break;
            }
        }
    }
    false
}

/// 按未加引号的 `;` `|` `&` 换行 `(` `)` 切段；引号内与转义字符不切。
fn shell_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' => quote = Some(ch),
            ';' | '|' | '&' | '\n' | '(' | ')' => {
                segments.push(&command[start..index]);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    segments.push(&command[start..]);
    segments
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

fn invoke_builtin(name: &str, args: &Value, task_ctx: Option<&str>, lane: Lane) -> ToolReply {
    invoke(&core_builtin(), &current_policy(lane), name, args, task_ctx)
}

async fn invoke_builtin_async(
    name: &str,
    args: &Value,
    task_ctx: Option<&str>,
    lane: Lane,
) -> ToolReply {
    let policy = current_policy(lane);
    if !task::is_task_tool(name) {
        return invoke(&core_builtin(), &policy, name, args, task_ctx);
    }
    if !policy.allow(name) {
        return ToolReply::failure(format!("工具未获授权: {name}"));
    }
    let result = task::call_async_task(args, task_ctx).await;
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

#[cfg(test)]
mod outside_root_guidance_tests {
    use super::*;
    use std::fs;

    #[test]
    fn appends_note_hint_for_notes_path() {
        let original = "~/.rumi/notes/x.md is outside /repo, the only directory this tool works in";
        let mapped = with_outside_root_guidance(Err(ToolExecutionError::refused(original)))
            .expect_err("should stay error");
        let message = mapped.message();
        assert!(message.starts_with(original));
        assert!(message.contains("rumi_note get/write"));
        assert!(mapped.is_refusal());
    }

    #[test]
    fn appends_shell_hint_for_other_path() {
        let original = "/tmp/x.md is outside /repo, the only directory this tool works in";
        let mapped = with_outside_root_guidance(Err(ToolExecutionError::other(original)))
            .expect_err("should stay error");
        let message = mapped.message();
        assert!(message.starts_with(original));
        assert!(message.contains("改用 shell"));
    }

    #[test]
    fn keeps_non_outside_error_unchanged() {
        let original = "permission denied";
        let mapped = with_outside_root_guidance(Err(ToolExecutionError::other(original)))
            .expect_err("should stay error");
        assert_eq!(mapped.message(), original);
    }

    #[test]
    fn scoped_description_mentions_rumi_note_for_notes() {
        let desc = scoped_tool_description("test");
        assert!(desc.contains("~/.rumi/notes 下笔记用 rumi_note get/write，不在这几个工具范围内"));
        assert!(desc.contains("目录外用 shell"));
    }

    #[test]
    fn no_extra_root_keeps_only_cwd_scope() {
        let cwd = std::env::temp_dir().join(format!(
            "rumi-coding-root-cwd-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        fs::create_dir_all(&cwd).unwrap();
        let conf = std::env::temp_dir().join(format!(
            "rumi-coding-root-conf-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        fs::create_dir_all(&conf).unwrap();
        let roots = coding_roots_from(Some(cwd.clone()), Some(conf.as_path()));
        assert_eq!(roots.readable_roots, vec![normalize_path(&cwd)]);
        fs::remove_dir_all(cwd).unwrap();
        fs::remove_dir_all(conf).unwrap();
    }

    #[tokio::test]
    async fn configured_extra_root_can_be_read() {
        let cwd = std::env::temp_dir().join(format!(
            "rumi-coding-root-main-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        let conf = std::env::temp_dir().join(format!(
            "rumi-coding-root-data-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        let extra = std::env::temp_dir().join(format!(
            "rumi-coding-root-extra-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&conf).unwrap();
        fs::create_dir_all(&extra).unwrap();
        fs::write(
            conf.join(crate::config::CONFIG_FILE),
            format!(r#"{{"tool_roots":["{}"]}}"#, extra.display()),
        )
        .unwrap();
        let file = extra.join("a.txt");
        fs::write(&file, "ok").unwrap();

        let roots = coding_roots_from(Some(cwd.clone()), Some(conf.as_path()));
        let seen = rig_tools::Seen::default();
        let adapters: Vec<Arc<ToolAdapter<rig_tools::Read>>> = roots
            .readable_roots
            .iter()
            .map(|base| {
                Arc::new(ToolAdapter::new(rig_tools::Read {
                    root: tool_root_from_base(base),
                    seen: seen.clone(),
                }))
            })
            .collect();
        let mut args = json!({"path": file.display().to_string()});
        let index = select_root_for_path_arg(&mut args, &roots.readable_roots).unwrap();
        let mut context = rig_core::tool::ToolContext::default();
        let result = adapters[index].run_with(&mut context, args).await;
        assert!(result.is_ok());

        fs::remove_dir_all(extra).unwrap();
        fs::remove_dir_all(conf).unwrap();
        fs::remove_dir_all(cwd).unwrap();
    }
}

/// 协议 v3：`external_tool.requested` → `session.tools.handlePendingToolCall` 的参数。
/// 会话与请求 id 在执行工具前校验；坏请求必须显式失败，不能留下悬空等待。
pub(crate) const HEADLESS_TOOLS_DISABLED: &str = "当前执行会话未启用该工具";

pub async fn handle_event(
    sid: &str,
    event: &Value,
    lane: Option<Lane>,
    read_access: Option<&task_read::Access>,
) -> Result<Option<Value>, String> {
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
    let session_result = match (read_access, name) {
        (Some(_), executor::NAME) => Some(executor::call_session(&args)),
        (Some(access), task_read::NAME) => task_read::call_if_read(access, &args).await,
        _ => None,
    };
    let session_blocked = lane == Some(Lane::Session)
        && (!session_lane_tool_allowed(name)
            || (name == reach::NAME && reach::is_ssh_call(&args)));
    let reply = if session_blocked {
        if name == reach::NAME && session_lane_tool_allowed(name) {
            ToolReply::failure(reach::SESSION_SSH_DENIAL)
        } else {
            ToolReply::failure(session_lane_denial(name))
        }
    } else if let Some(result) = session_result {
        match result {
            Ok(value) => ToolReply::success(text_of(value)),
            Err(error) => ToolReply::failure(error),
        }
    } else if let Some(lane) = lane {
        let name = name.to_owned();
        let task = session_task(sid);
        tokio::task::spawn_blocking(move || invoke_builtin(&name, &args, task.as_deref(), lane))
            .await
            .map_err(|error| format!("本地工具执行失败：{error}"))?
    } else {
        ToolReply::failure(HEADLESS_TOOLS_DISABLED)
    };
    Ok(Some(json!({
        "sessionId": sid,
        "requestId": request_id,
        "result": reply.wire(),
    })))
}

/// 描述长度预算：描述是发给模型的常驻上下文，加句子前先看这里还有没有余量。
///
/// 上限＝本轮实测字节数＋一小截余量，不是软提示：要加句子就先把数字改大，
/// 顺带想一遍这句子该不该进描述（能落到 schema 字段上的优先落字段）。
/// 单篇上限防某一件工具无限膨胀，总和上限防「每件加一点」合起来吃掉窗口。
#[cfg(test)]
mod shell_wait_tests {
    use super::*;

    #[test]
    fn rejects_sleep_at_the_command_position() {
        assert!(waits_with_sleep("sleep 30"));
        assert!(waits_with_sleep("echo a; sleep 5"));
        assert!(waits_with_sleep("/bin/sleep 2"));
        assert!(waits_with_sleep("while true; do sleep 5; done"));
        assert!(waits_with_sleep("(sleep 1)"));
        assert!(waits_with_sleep("$(sleep 1)"));
        assert!(waits_with_sleep("curl x & wait"));
    }

    #[test]
    fn keeps_sleep_as_plain_text() {
        assert!(!waits_with_sleep("echo sleep"));
        assert!(!waits_with_sleep("grep -n sleep file"));
        assert!(!waits_with_sleep("echo \"a; sleep 5\""));
        assert!(!waits_with_sleep("echo 'sleep 5'"));
        assert!(!waits_with_sleep("sleepwalk 1"));
        assert!(!waits_with_sleep("waitress start"));
    }
}

#[cfg(test)]
mod tool_description_budget_tests {
    use super::*;

    /// (工具名, 本轮基线字节数, 单篇上限)。上限只留一小截余量，加一句就撞线。
    /// rumi_task 动作面默认全开，描述列出整个动作目录的标签，基线随之增大。
    const BUDGET: [(&str, usize, usize); 6] = [
        ("rumi_task", 188, 216),
        ("rumi_note", 271, 288),
        ("rumi_executor", 256, 272),
        ("rumi_cron", 202, 208),
        ("rumi_skill", 179, 192),
        ("rumi_reach", 163, 176),
    ];

    const TOTAL_BUDGET: usize = 1290;

    fn measured() -> Vec<(&'static str, usize)> {
        vec![
            ("rumi_task", task::Task.description().len()),
            ("rumi_note", note::Note.description().len()),
            ("rumi_executor", executor::Executor.description().len()),
            ("rumi_cron", cron::Cron.description().len()),
            ("rumi_skill", skill::Skill.description().len()),
            ("rumi_reach", reach::Reach.description().len()),
        ]
    }

    #[test]
    fn each_description_within_budget() {
        let got = measured();
        assert_eq!(got.len(), BUDGET.len(), "入口数与预算表不一致");
        for (name, base, cap) in BUDGET {
            let found = got
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, b)| *b)
                .unwrap_or_else(|| panic!("{name} 不在 measured() 里"));
            assert!(
                found <= cap,
                "{name} 描述 {found} 字节超过上限 {cap}（基线 {base}）；要加句子先改 BUDGET"
            );
        }
    }

    #[test]
    fn total_description_within_budget() {
        let total: usize = measured().iter().map(|(_, b)| *b).sum();
        assert!(
            total <= TOTAL_BUDGET,
            "描述合计 {total} 字节超过上限 {TOTAL_BUDGET}；要加句子先改 TOTAL_BUDGET"
        );
    }
}
