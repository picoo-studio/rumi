//! 任务工具层：复用 `task_ops` 的读取投影与请求编码，不反向依赖 CLI 分发流程。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::client::device::{rpc_target, HubCandidate};
use crate::prompts::task as prompt;

pub struct Task;

pub(crate) fn is_task_tool(name: &str) -> bool {
    name == "rumi_task"
}

const WAIT: Duration = Duration::from_secs(10);
pub(crate) const CREATE_RECEIPT_PREFIX: &str = "RUMI_TASK_CREATED ";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskRoute {
    InProcess,
    HubLocal { owner: String },
    PreferredHub { data: PathBuf, owner: String },
}

pub(crate) type HubDispatch = Arc<dyn Fn(TaskToolRequest) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);
static OWNER: Mutex<String> = Mutex::new(String::new());

#[derive(Debug, Clone)]
pub(crate) enum TaskToolRequest {
    Create {
        text: String,
        runner: String,
        to: Option<String>,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        from: String,
        dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
    },
    /// 改派卡住或排队的任务（仅 action=reassign 使用）。
    Reassign {
        task_id: String,
        runner: String,
        note: Option<String>,
        from: String,
    },
    Update {
        task_id: String,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
        from: String,
    },
    Control {
        task_id: String,
        action: TaskAction,
        /// 只给 stop 用：结案理由，写进任务结果；不传就保持原结果。
        text: Option<String>,
        from: String,
    },
    /// 只读动作转发：由 Hub 侧账本执行，供远端会话读 list/board/show。
    Read { args: Value },
    /// 挂外部链接；经 Hub 账本写入，不在客户端本地写。
    Link {
        task_id: String,
        kind: String,
        reference: String,
        open: Option<String>,
        label: Option<String>,
        from: String,
    },
    Continue {
        task_id: String,
        text: String,
        from: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Create,
    Promote,
    List,
    Board,
    Show,
    Wait,
    Reassign,
    Update,
    Link,
    Stop,
    Pause,
    Cancel,
    Delete,
    Resume,
    Start,
    Continue,
}

/// action 的单一入口：名字、描述标签与参数提示只在这张表里定义。
/// parse、schema enum、报错文案和工具描述全部从这里派生，别处不再复制名单。
struct ActionSpec {
    action: Action,
    name: &'static str,
    label: &'static str,
    usage: &'static str,
}

const ACTION_CATALOG: &[ActionSpec] = &[
    ActionSpec { action: Action::Create, name: "create", label: "建卡", usage: "text[/assignee]" },
    // 显性升卡入口：会话内一条计划直接升成卡，与 create 同一条建卡通道，不新增卡状态。
    ActionSpec { action: Action::Promote, name: "promote", label: "升卡", usage: "text[/assignee]（会话内一条计划升成卡）" },
    ActionSpec { action: Action::List, name: "list", label: "列卡", usage: "可选 status/limit" },
    ActionSpec { action: Action::Board, name: "board", label: "看板", usage: "可选 done_limit" },
    ActionSpec { action: Action::Show, name: "show", label: "查卡", usage: "task_id" },
    ActionSpec { action: Action::Wait, name: "wait", label: "等结果", usage: "task_id" },
    ActionSpec { action: Action::Reassign, name: "reassign", label: "改派", usage: "task_id/assignee" },
    ActionSpec { action: Action::Update, name: "update", label: "改卡", usage: "task_id+要改字段" },
    ActionSpec { action: Action::Link, name: "link", label: "挂链接", usage: "task_id/kind/reference" },
    ActionSpec { action: Action::Stop, name: "stop", label: "停他卡", usage: "task_id（他卡）" },
    ActionSpec { action: Action::Pause, name: "pause", label: "暂停", usage: "task_id" },
    ActionSpec { action: Action::Cancel, name: "cancel", label: "取消他卡", usage: "task_id（他卡）" },
    ActionSpec { action: Action::Delete, name: "delete", label: "删卡", usage: "task_id" },
    ActionSpec { action: Action::Resume, name: "resume", label: "恢复", usage: "task_id" },
    ActionSpec { action: Action::Start, name: "start", label: "启动", usage: "task_id" },
    // 向已有卡追加要求：与 TUI 追问同走 Hub continue_task，不新建卡。
    ActionSpec { action: Action::Continue, name: "continue", label: "追加要求", usage: "task_id/text（向已有卡追加要求）" },
];

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        let normalized = raw.trim().to_ascii_lowercase();
        ACTION_CATALOG
            .iter()
            .find(|spec| spec.name == normalized)
            .map(|spec| spec.action)
            .ok_or_else(|| {
                format!("未知 action: {normalized}；可用动作以工具 schema 的 action enum 为准")
            })
    }

    fn spec(self) -> &'static ActionSpec {
        ACTION_CATALOG
            .iter()
            .find(|spec| spec.action == self)
            .expect("ACTION_CATALOG 覆盖全部 action")
    }
}

/// 当前生效的动作面：展示与运行时允许都以 task lane 的 allow-list 为准。
pub(crate) struct ActionSurface {
    specs: Vec<&'static ActionSpec>,
}

impl ActionSurface {
    fn names(&self) -> Vec<&'static str> {
        self.specs.iter().map(|spec| spec.name).collect()
    }

    fn labels(&self) -> Vec<&'static str> {
        self.specs.iter().map(|spec| spec.label).collect()
    }

    fn usage_entries(&self) -> Vec<(&'static str, &'static str)> {
        self.specs.iter().map(|spec| (spec.name, spec.usage)).collect()
    }

    fn advertises(&self, action: Action) -> bool {
        self.specs.iter().any(|spec| spec.action == action)
    }

    fn allows(&self, action: Action) -> bool {
        self.advertises(action)
    }
}

/// 默认展示面（未配置权限时）：task lane 默认全放行，整个动作目录都可见。
/// 测试用它核对两桥派生一致。
#[cfg(test)]
pub(crate) fn default_advertised_names() -> Vec<&'static str> {
    action_surface(None).names()
}

/// 动作面复用 task lane 的 allow-list 行为：按 `rumi_task`（整工具）或
/// `rumi_task/<动作>` 做同一套 glob 匹配。默认 AllowAll＝全开；显式名单则只
/// 放行匹配到的动作。配置写坏（Broken）时全部拒绝，与工具名单一致。
pub(crate) fn action_surface(dir: Option<&Path>) -> ActionSurface {
    use crate::security::perm::{self, Lane, PermissionPolicy};
    let policy = perm::load(dir, Lane::Task);
    let specs = ACTION_CATALOG
        .iter()
        .filter(|spec| policy.allow("rumi_task") || policy.allow(&format!("rumi_task/{}", spec.name)))
        .collect();
    ActionSurface { specs }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    action: String,
    #[serde(default)]
    handoff: bool,
    #[serde(default)]
    await_result: bool,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    detail: Option<ShowDetail>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
    #[serde(default)]
    assignee: Option<String>,
    /// 以下两个字段不在 schema 里下发，只做兼容解析。
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    to: Option<String>,
    /// 旧验收项兼容解析（reach assign 仍会转交）：不再作门禁，并入目标正文。
    #[serde(default)]
    acceptance: Option<Vec<String>>,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    resources: Option<Vec<String>>,
    #[serde(default)]
    depends_on: Option<Vec<String>>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    done_limit: Option<usize>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    open: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    from: Option<String>,
    /// list 的状态筛选；不传只看活跃任务。
    #[serde(default)]
    status: Option<String>,
    /// list 是否连软删卡（deleted=true）一起列出。
    #[serde(default)]
    include_deleted: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ShowDetail {
    Title,
    Goal,
    Steps,
    Events,
    Links,
    DeliveryState,
    DeliveryResult,
    Dispatch,
    Result,
}

pub(super) fn show_detail_schema() -> Value {
    json!({
        "type":"string","enum":["title","goal","steps","events","links","delivery_state","delivery_result","dispatch","result"],
        "description":prompt::DETAIL
    })
}

impl Task {
    /// schema 的动作面从 action 目录派生，随外层配置变化；dir=None 用默认面。
    pub(crate) fn parameters_for(dir: Option<&Path>) -> Value {
        let surface = action_surface(dir);
        json!({
            "type":"object","additionalProperties":false,"required":["action"],
            "properties":{
                "action":{
                    "type":"string","enum":surface.names(),
                    "description":prompt::action_description(&surface.usage_entries())
                },
                "task_id":{"type":"string"},
                "handoff":{"type":"boolean","description":prompt::HANDOFF},
                "await_result":{"type":"boolean","description":prompt::AWAIT_RESULT},
                "text":{"type":"string"},
                "assignee":{"type":"string","description":prompt::ASSIGNEE},
                "depends_on":{"type":"array","items":{"type":"string"},"description":prompt::DEPENDS_ON},
                "dispatch":{
                    "type":"object","additionalProperties":false,"required":["input","output"],
                    "properties":{
                        "input":{"type":"object","additionalProperties":false,"required":["reference","version"],
                            "properties":{"reference":{"type":"string"},"version":{"type":"string"}}},
                        "output":{"type":"object","additionalProperties":false,"required":["reference","subject"],
                            "properties":{"reference":{"type":"string","description":prompt::OUTPUT_REFERENCE},"subject":{"type":"string"}}}
                    }
                },
                "detail":show_detail_schema(),
                "offset":{"type":"integer","minimum":0,"description":prompt::OFFSET}
            }
        })
    }
}

impl Tool for Task {
    fn name(&self) -> &'static str {
        "rumi_task"
    }

    fn description(&self) -> String {
        let surface = action_surface(crate::data_dir());
        prompt::tool_description(&surface.labels(), surface.advertises(Action::Wait))
    }

    fn parameters(&self) -> Value {
        Self::parameters_for(crate::data_dir())
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        self.call_task(args, None)
    }

    fn call_task(&self, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
        // 展示面随外层配置；未显式配置时运行时保持全量兼容，旧会话仍发全部动作。
        execute(&crate::data_dir_or_default(), args, task_ctx)
    }
}

pub(crate) fn created_id(result: &str) -> Option<String> {
    let value: Value = serde_json::from_str(result).ok()?;
    created_task_id(&value).map(str::to_string)
}

fn created_task_id(value: &Value) -> Option<&str> {
    if value["phase"] != "created" {
        return None;
    }
    value["task_id"]
        .as_str()
        .filter(|id| crate::ledger::task::safe(id))
}

pub(crate) fn handoff_request(args: &str) -> Option<bool> {
    let args: TaskArgs = serde_json::from_str(args).ok()?;
    (!args.await_result
        && matches!(
            Action::parse(&args.action).ok()?,
            Action::Create | Action::Promote
        ))
    .then_some(args.handoff)
}

pub(super) async fn call_async_task(args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    execute_async(&crate::data_dir_or_default(), args, task_ctx).await
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    super::hub_link::configure(host, port, token);
}

pub(crate) fn set_owner(name: &str) {
    if let Ok(mut owner) = OWNER.lock() {
        *owner = name.into();
    }
}

fn owner_name() -> Option<String> {
    OWNER
        .lock()
        .ok()
        .map(|owner| owner.trim().to_string())
        .filter(|owner| !owner.is_empty())
}

pub(crate) fn configured_hub() -> Option<HubCandidate> {
    super::hub_link::current()
}

pub(crate) fn install_hub_dispatch(dispatch: HubDispatch) {
    *HUB_DISPATCH.lock().unwrap() = Some(dispatch);
}

pub(crate) fn clear_hub_dispatch() {
    HUB_DISPATCH.lock().unwrap().take();
}

pub(crate) fn execute(data: &Path, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    match prepare(data, args, task_ctx)? {
        PreparedTask::Ready(value) => Ok(value),
        PreparedTask::Wait(id) => wait_task_sync(data, &id),
        PreparedTask::Mutate(req, reply) => {
            let mut value = request_mutating(data, req)?;
            if let Some(id) = reply.awaited_task_id(&value).map(str::to_owned) {
                let observation = wait_task_sync(data, &id);
                attach_observation(&mut value, &id, observation);
            }
            Ok(reply.finish(value))
        }
    }
}

pub(crate) async fn execute_async(
    data: &Path,
    args: &Value,
    task_ctx: Option<&str>,
) -> Result<Value, String> {
    match prepare(data, args, task_ctx)? {
        PreparedTask::Ready(value) => Ok(value),
        PreparedTask::Wait(id) => wait_task(data, &id, WAIT).await,
        PreparedTask::Mutate(req, reply) => {
            let mut value = request_mutating_async(data, req).await?;
            if let Some(id) = reply.awaited_task_id(&value).map(str::to_owned) {
                let observation = wait_task(data, &id, WAIT).await;
                attach_observation(&mut value, &id, observation);
            }
            Ok(reply.finish(value))
        }
    }
}

enum PreparedTask {
    Ready(Value),
    Wait(String),
    Mutate(TaskToolRequest, TaskReply),
}

enum TaskReply {
    Forward,
    Create { await_result: bool },
    Reassign { task_id: String, runner: String },
}

impl TaskReply {
    fn awaited_task_id<'a>(&self, value: &'a Value) -> Option<&'a str> {
        match self {
            Self::Create { await_result: true } => created_task_id(value),
            _ => None,
        }
    }

    fn finish(self, value: Value) -> Value {
        match self {
            Self::Forward | Self::Create { .. } => value,
            Self::Reassign { task_id, runner } => json!({
                "task_id": task_id,
                "phase": "reassign",
                "runner": runner,
                "note": "已改派，任务回到排队并在原任务线程里接着跑"
            }),
        }
    }
}

fn prepare(data: &Path, args: &Value, task_ctx: Option<&str>) -> Result<PreparedTask, String> {
    let raw_args = args.clone();
    let args: TaskArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_task 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    let surface = action_surface(Some(data));
    if !surface.allows(action) {
        return Err(format!(
            "action {} 未在 permissions.task.allow 开放；当前允许：{}",
            action.spec().name,
            surface.names().join("/")
        ));
    }
    if matches!(action, Action::List | Action::Board | Action::Show) && remote_hub_only() {
        return Ok(PreparedTask::Mutate(
            TaskToolRequest::Read { args: raw_args },
            TaskReply::Forward,
        ));
    }
    if args.await_result && (!matches!(action, Action::Create | Action::Promote) || args.handoff) {
        return Err("await_result 只能用于 create/promote，不能和 handoff 同用".into());
    }
    match action {
        Action::List => list_tasks(
            data,
            args.limit,
            args.status.as_deref(),
            args.include_deleted.unwrap_or(false),
        )
        .map(PreparedTask::Ready),
        Action::Board => board_tasks(data, args.done_limit).map(PreparedTask::Ready),
        Action::Show => show_task(data, &args).map(PreparedTask::Ready),
        Action::Wait => wait_target(data, &args, task_ctx).map(PreparedTask::Wait),
        Action::Create | Action::Promote => {
            let verb = action.spec().name;
            let mut text = require_create_text(&args, verb)?;
            if let Some(acceptance) = args.acceptance.as_ref().filter(|items| !items.is_empty()) {
                // 旧验收项不再作结构化门禁：并入目标正文，供交付对照。
                text.push_str("\n\n核对参考（原验收项）：");
                for item in acceptance {
                    text.push_str("\n- ");
                    text.push_str(item);
                }
            }
            let dispatch = optional_dispatch(&args)?;
            let runner = resolve_assignee(&args)?;
            let from = args.from.clone().unwrap_or_default();
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Create {
                    text,
                    runner,
                    to: args.to.filter(|to| !to.trim().is_empty()),
                    priority: args.priority.unwrap_or(crate::ledger::task::AUTO_PRIORITY),
                    resources: args.resources.unwrap_or_default(),
                    depends_on: args.depends_on.unwrap_or_default(),
                    from,
                    dispatch,
                },
                TaskReply::Create {
                    await_result: args.await_result,
                },
            ))
        }
        Action::Reassign => {
            let runner = require_reassign_target(&args)?;
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            if is_current_task(data, &task_id, task_ctx) {
                return Err("不能在本卡执行轮改派本卡；请从卡片发送 /reassign <执行器> 或由独立会话处理，不要在本轮自停".into());
            }
            let from = resolve_reassign_from(data, &task_id, args.from.clone())?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Reassign {
                    task_id: task_id.clone(),
                    runner: runner.clone(),
                    note: args.text,
                    from,
                },
                TaskReply::Reassign { task_id, runner },
            ))
        }
        Action::Update => {
            require_non_empty_update(&args)?;
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Update {
                    task_id,
                    priority: args.priority,
                    resources: args.resources,
                    depends_on: args.depends_on,
                    from,
                },
                TaskReply::Forward,
            ))
        }
        Action::Link => {
            if !remote_hub_only() {
                return link_task(data, &args).map(PreparedTask::Ready);
            }
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Link {
                    task_id,
                    kind: args.kind.clone().unwrap_or_default(),
                    reference: args.reference.clone().unwrap_or_default(),
                    open: args.open.clone(),
                    label: args.label.clone(),
                    from: args
                        .from
                        .clone()
                        .or_else(owner_name)
                        .unwrap_or_else(|| rumi_core::protocol::DEFAULT_SOURCE.to_string()),
                },
                TaskReply::Forward,
            ))
        }
        Action::Stop
        | Action::Pause
        | Action::Cancel
        | Action::Delete
        | Action::Resume
        | Action::Start => {
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            if matches!(action, Action::Stop | Action::Cancel)
                && is_current_task(data, &task_id, task_ctx)
            {
                return Err(
                    "不能在本卡执行轮停止自身；请结束本轮并由卡片或独立会话执行停止/改派".into(),
                );
            }
            let from = resolve_control_from(data, &task_id, args.from, task_ctx)?;
            let action = match action {
                Action::Stop | Action::Cancel => TaskAction::Stop,
                Action::Pause => TaskAction::Pause,
                Action::Delete => TaskAction::Delete,
                Action::Resume => TaskAction::Resume,
                Action::Start => TaskAction::Start,
                _ => unreachable!(),
            };
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Control {
                    task_id,
                    action,
                    text: args.text.clone(),
                    from,
                },
                TaskReply::Forward,
            ))
        }
        Action::Continue => {
            let task_id = require_task_id(&args)?;
            let text = args
                .text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or("continue 需要非空 text")?
                .to_string();
            let task_id = resolve_task_for_action(data, task_id)?;
            // 收尾口径在工具层把住：Hub continue_task 对已结束任务线仍可续跑（语义不变），
            // 但会话工具面只给未收尾的卡追加要求，已收尾的引导去 create 建新卡。
            // 远程 hub-only 时本地没有账本，交由 Hub 按其原有语义处理。
            if !remote_hub_only() {
                if let Some(record) = crate::ledger::task::load(data, &task_id) {
                    if record.status.is_closed() {
                        return Err(format!(
                            "任务 {task_id} 已收尾（done）：continue 只给在跑或排队的卡追加要求；新需求请用 create 建新卡"
                        ));
                    }
                }
            }
            let from = resolve_from(data, &task_id, args.from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Continue { task_id, text, from },
                TaskReply::Forward,
            ))
        }
    }
}

/// dispatch 是可选的交付坐标：传了就按核心账本的口径校验，不传也能建卡。
fn optional_dispatch(
    args: &TaskArgs,
) -> Result<Option<rumi_core::protocol::TaskDispatchSpec>, String> {
    let Some(spec) = args.dispatch.as_ref() else {
        return Ok(None);
    };
    crate::ledger::task::validate_dispatch_spec(spec)?;
    Ok(Some(spec.clone()))
}

fn require_task_id(args: &TaskArgs) -> Result<&str, String> {
    let id = args
        .task_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("task_id 不能为空")?;
    Ok(id)
}

fn require_create_text(args: &TaskArgs, verb: &str) -> Result<String, String> {
    let text = args
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("{verb} 需要非空 text"))?;
    Ok(text.to_string())
}

fn resolve_assignee(args: &TaskArgs) -> Result<String, String> {
    let raw = args
        .assignee
        .as_deref()
        .or(args.runner.as_deref())
        .unwrap_or_default()
        .trim()
        .to_string();
    // 缺省交给 Hub 自动路由：对外只有一个 rumi，执行位置沉入后台。
    if raw.is_empty() {
        return Ok(raw);
    }
    if !(rumi_core::protocol::valid_runner(&raw)
        || rumi_core::protocol::is_device_agent_target(&raw))
    {
        return Err("assignee 非法（需执行器名称或 owner/device/agent 格式的设备目标）".into());
    }
    Ok(raw)
}

fn require_reassign_target(args: &TaskArgs) -> Result<String, String> {
    let executor = args
        .assignee
        .as_deref()
        .or(args.runner.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("reassign 需要 assignee")?
        .to_string();
    if !(rumi_core::protocol::valid_runner(&executor)
        || rumi_core::protocol::is_device_agent_target(&executor))
    {
        return Err("assignee 非法（需执行器名称或 owner/device/agent 格式的设备目标）".into());
    }
    Ok(executor)
}

pub(crate) fn execute_read_in(data: &Path, args: &Value) -> Result<Value, String> {
    let args: TaskArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_task 参数无效：{error}"))?;
    match Action::parse(&args.action)? {
        Action::List => list_tasks(
            data,
            args.limit,
            args.status.as_deref(),
            args.include_deleted.unwrap_or(false),
        ),
        Action::Board => board_tasks(data, args.done_limit),
        Action::Show => show_task(data, &args),
        _ => Err("Hub 侧只接受 list/board/show 读动作".into()),
    }
}

fn resolve_task(data: &Path, id: &str) -> Result<String, String> {
    crate::task_ops::resolve_task_id(data, id).ok_or_else(|| format!("找不到任务: {id}"))
}

fn resolve_task_for_action(data: &Path, id: &str) -> Result<String, String> {
    if !remote_hub_only() {
        resolve_task(data, id)
    } else {
        let id = id.trim();
        if id.is_empty() {
            return Err("task_id 不能为空".into());
        }
        Ok(id.to_string())
    }
}

fn resolve_from(data: &Path, task_id: &str, from: Option<String>) -> Result<String, String> {
    let from = from
        .map(|from| from.trim().to_string())
        .filter(|from| !from.is_empty())
        // 记录里的 source.from 可能是空串（旧卡与软删卡）：空串不算取到，不能拿去撞校验。
        .or_else(|| {
            (!remote_hub_only()).then(|| {
                crate::ledger::task::load(data, task_id)
                    .map(|record| record.source.from.trim().to_string())
                    .filter(|source| !source.is_empty())
            })?
        })
        .or_else(owner_name)
        .ok_or("控制/续跑缺少 from，且任务记录里没有 source.from")?;
    if !rumi_core::protocol::valid_source(&from) {
        return Err("from 非法（长度需 1-24，且不能含 /）".into());
    }
    Ok(from)
}

fn resolve_control_from(
    data: &Path,
    task_id: &str,
    from: Option<String>,
    task_ctx: Option<&str>,
) -> Result<String, String> {
    if let Some(explicit) = from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    {
        if !rumi_core::protocol::valid_source(&explicit) {
            return Err("from 非法（长度需 1-24，且不能含 /）".into());
        }
        return Ok(explicit);
    }
    if let Some(runner) = task_ctx
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .and_then(|id| (!remote_hub_only()).then(|| crate::ledger::task::load(data, id))?)
        .map(|record| record.runner)
        .map(|runner| {
            if let Some((_, _, agent)) = rumi_core::protocol::device_agent_parts(runner.trim()) {
                agent
            } else {
                runner.trim().to_string()
            }
        })
        .filter(|runner| !runner.is_empty() && rumi_core::protocol::valid_source(runner))
    {
        return Ok(runner);
    }
    resolve_from(data, task_id, from)
}

/// When the model is rumi acting for the user, do not keep rumi as the
/// requester if a human initiator or session owner is available.
fn resolve_reassign_from(
    data: &Path,
    task_id: &str,
    from: Option<String>,
) -> Result<String, String> {
    let from = resolve_from(data, task_id, from)?;
    if !rumi_core::protocol::is_rumi(&from) {
        return Ok(from);
    }
    if let Some(source) = (!remote_hub_only())
        .then(|| crate::ledger::task::load(data, task_id))
        .flatten()
        .map(|record| record.source.from)
        .filter(|source| {
            !source.trim().is_empty()
                && !rumi_core::protocol::is_rumi(source)
                && rumi_core::protocol::valid_source(source)
        })
    {
        return Ok(source);
    }
    if let Some(owner) = owner_name().filter(|owner| {
        !rumi_core::protocol::is_rumi(owner) && rumi_core::protocol::valid_source(owner)
    }) {
        return Ok(owner);
    }
    Ok(from)
}

fn list_tasks(
    data: &Path,
    limit: Option<usize>,
    status: Option<&str>,
    include_deleted: bool,
) -> Result<Value, String> {
    if !data.exists() {
        return Err(format!("数据目录不存在: {}", data.display()));
    }
    // 默认只给活跃任务：已收尾（done）的历史卡不进初始化上下文。
    let want = status
        .map(str::trim)
        .filter(|want| !want.is_empty())
        .map(str::to_ascii_lowercase);
    // task::list / list_open 都先滤掉 deleted，要软删卡得直接从记录取。
    let with_deleted = || crate::ledger::task::matching(data, |_| true);
    let mut records: Vec<crate::ledger::task::TaskRecord> = match &want {
        Some(want) => {
            // 旧状态名（planned/queued/paused/failed…）按核心账本映射到三态再筛。
            let wanted = crate::ledger::task::TaskStatus::from_name(want);
            let base = if include_deleted {
                with_deleted()
            } else {
                crate::ledger::task::list(data)
            };
            base.into_iter()
                .filter(|record| {
                    // 自动收口的卡仍可显式按状态查；只有搬进归档目录的才查不到。
                    !record.archive_moved()
                        && (include_deleted || !record.deleted)
                        && wanted.is_some_and(|status| record.status == status)
                })
                .collect()
        }
        // include_deleted 时只多放一类：软删且未归档的卡（含已完结的），状态取记录原值。
        None if include_deleted => with_deleted()
            .into_iter()
            .filter(|record| {
                !record.archive_moved() && (record.deleted || !record.status.is_closed())
            })
            .collect(),
        None => crate::ledger::task::list_open(data),
    };
    if let Some(limit) = limit {
        records.truncate(limit.max(1));
    }
    let tasks: Vec<_> = records
        .into_iter()
        .map(|record| {
            let mut row = json!({
                "id": record.id,
                "status": record.status.as_str(),
                "title": record.title,
                "headline": list_headline(&record),
                "updated_ms": record.updated_ms,
            });
            if include_deleted {
                row["deleted"] = json!(record.deleted);
            }
            row
        })
        .collect();
    let note = if include_deleted {
        "含软删卡（deleted=true，状态为记录原值）；步骤与结果用 show 取，已收尾须显式传 status=done"
    } else {
        "只含活跃任务；步骤与结果用 show 取，已收尾须显式传 status=done"
    };
    Ok(json!({
        "phase": "listed",
        "tasks": tasks,
        "note": note
    }))
}

/// 列表用的轻量一行摘要：当前步骤标题，退化为结果首行。
fn list_headline(record: &crate::ledger::task::TaskRecord) -> String {
    if let Some(step) = record
        .steps
        .iter()
        .find(|step| step.n == record.cursor && !step.title.trim().is_empty())
    {
        return crate::clip_head(step.title.trim(), 120);
    }
    crate::clip_head(crate::first_line(&record.result), 120)
}

const SHOW_MAX_BYTES: usize = 8 * 1024;
const SHOW_FIELD_BYTES: usize = 1536;
// Each source byte can expand to at most six bytes when encoded in a JSON string.
const SHOW_DETAIL_PAGE_BYTES: usize = 1024;

fn show_task(data: &Path, args: &TaskArgs) -> Result<Value, String> {
    let id = require_task_id(args)?;
    if args.offset.is_some() && args.detail.is_none() {
        return Err("show 的 offset 需要同时指定 detail".into());
    }
    let task_id = resolve_task(data, id)?;
    let Some(record) = crate::ledger::task::projected(data, &task_id) else {
        return Err(format!("找不到任务: {id}"));
    };
    show_record(&record, args.detail, args.offset)
}

pub(super) fn show_record(
    record: &crate::ledger::task::TaskRecord,
    detail: Option<ShowDetail>,
    offset: Option<usize>,
) -> Result<Value, String> {
    match (detail, offset) {
        (Some(detail), offset) => show_detail(record, detail, offset.unwrap_or(0)),
        (None, None) => Ok(show_summary(record)),
        (None, Some(_)) => Err("show 的 offset 需要同时指定 detail".into()),
    }
}

fn show_summary(record: &crate::ledger::task::TaskRecord) -> Value {
    let mut reply = json!({
        "phase":"shown",
        "task_id": record.id,
        "status": record.status.as_str(),
        "truncated_fields": [],
        "detail_hint": "长字段或历史事件用 show + detail 按字段读；续读传 next_offset。",
        "task": {
            "id": record.id,
            "status": record.status.as_str(),
            "runner": record.runner,
            "latest_job_id": record.jobs.last(),
            "last_reassign": record.last_reassign,
            "cursor": record.cursor,
            "step_count": record.steps.len(),
            "event_count": record.events.len(),
            "updated_ms": record.updated_ms
        }
    });
    let mut truncated = Vec::new();
    // Reserve space for the truncation metadata; prefer exact delivery and dispatch fields.
    let mut remaining = (SHOW_MAX_BYTES - 256usize).saturating_sub(reply.to_string().len());
    for detail in [
        ShowDetail::DeliveryState,
        ShowDetail::Dispatch,
        ShowDetail::Title,
        ShowDetail::Goal,
        ShowDetail::Steps,
        ShowDetail::Result,
        ShowDetail::DeliveryResult,
        ShowDetail::Links,
    ] {
        let (key, value) = detail.field(record);
        let overhead = key.len() + 4;
        let available = remaining.saturating_sub(overhead);
        let budget = match detail {
            ShowDetail::DeliveryState | ShowDetail::Dispatch => available,
            _ => available.min(SHOW_FIELD_BYTES),
        };
        let full_len = value.to_string().len();
        if full_len <= budget {
            reply["task"][key] = value;
            remaining -= full_len + overhead;
            continue;
        }
        truncated.push(key);
        let preview = match value {
            Value::String(text) => Some(json!(crate::clip_ends(&text, budget / 6))),
            Value::Array(_) if matches!(detail, ShowDetail::Steps) => {
                Some(step_preview(record, budget))
            }
            _ => None,
        };
        if let Some(preview) = preview {
            let len = preview.to_string().len();
            if len <= budget {
                reply["task"][key] = preview;
                remaining -= len + overhead;
            }
        }
    }
    reply["truncated_fields"] = json!(truncated);
    reply
}

fn step_preview(record: &crate::ledger::task::TaskRecord, budget: usize) -> Value {
    use rumi_core::protocol::StepStatus;

    let steps = &record.steps;
    let start = steps
        .iter()
        .position(|step| step.n == record.cursor)
        .or_else(|| {
            steps
                .iter()
                .position(|step| {
                    !matches!(
                        step.status,
                        StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
                    )
                })
        })
        .unwrap_or(steps.len().saturating_sub(1));
    let mut items = Vec::new();
    let mut remaining = budget.saturating_sub(2);
    for step in steps.iter().skip(start).take(3) {
        let row = json!({
            "n": step.n,
            "status": step.status,
            "title": crate::clip_head(&step.title, 120),
        });
        let size = row.to_string().len() + usize::from(!items.is_empty());
        if size > remaining {
            break;
        }
        items.push(row);
        remaining -= size;
    }
    Value::Array(items)
}

impl ShowDetail {
    fn field(self, record: &crate::ledger::task::TaskRecord) -> (&'static str, Value) {
        match self {
            Self::Title => ("title", json!(record.title)),
            Self::Goal => ("goal", json!(record.goal)),
            Self::Steps => ("steps", json!(record.steps)),
            Self::Events => ("events", json!(record.events)),
            Self::Links => ("links", json!(crate::task_ops::links_note_first(record))),
            Self::DeliveryState => ("delivery_state", record.delivery_state()),
            Self::DeliveryResult => ("delivery_result", json!(record.current_delivery_result())),
            Self::Dispatch => ("dispatch", json!(record.dispatch_spec)),
            Self::Result => ("result", json!(record.result)),
        }
    }
}

fn show_detail(
    record: &crate::ledger::task::TaskRecord,
    detail: ShowDetail,
    offset: usize,
) -> Result<Value, String> {
    let (field, value) = detail.field(record);
    let (format, text) = match value {
        Value::String(text) => ("text", text),
        other => ("json", other.to_string()),
    };
    if !text.is_char_boundary(offset) {
        return Err("show 的 offset 无效，请使用上次回执的 next_offset".into());
    }
    let end = text.floor_char_boundary(offset.saturating_add(SHOW_DETAIL_PAGE_BYTES));
    Ok(json!({
        "phase": "detail",
        "task_id": record.id,
        "field": field,
        "format": format,
        "offset": offset,
        "next_offset": (end < text.len()).then_some(end),
        "content": &text[offset..end],
    }))
}

fn is_current_task(data: &Path, task_id: &str, task_ctx: Option<&str>) -> bool {
    task_ctx == Some(task_id)
        || (!remote_hub_only()
            && task_ctx
                .and_then(|id| crate::ledger::task::owner(data, id))
                .as_deref()
                == Some(task_id))
}

fn wait_target(data: &Path, args: &TaskArgs, task_ctx: Option<&str>) -> Result<String, String> {
    let task_id = resolve_task_for_action(data, require_task_id(args)?)?;
    if is_current_task(data, &task_id, task_ctx) {
        return Err("不能等待自己正在执行的任务".into());
    }
    Ok(task_id)
}

fn wait_task_sync(data: &Path, id: &str) -> Result<Value, String> {
    let data = data.to_path_buf();
    let id = id.to_owned();
    super::run_async_in_new_thread(
        "wait 运行时创建失败",
        "wait 线程异常退出",
        move || async move { wait_task(&data, &id, WAIT).await },
    )
}

fn attach_observation(value: &mut Value, id: &str, observation: Result<Value, String>) {
    value["observation"] = observation
        .unwrap_or_else(|error| json!({"phase": "wait_error", "task_id": id, "error": error}));
    value["note"] = json!("已建卡；后续状态和回执见 observation。");
}

async fn wait_task(data: &Path, task_id: &str, budget: Duration) -> Result<Value, String> {
    if remote_hub_only() {
        return wait_task_remote(task_id, budget).await;
    }
    wait_task_with_poll(data, task_id, budget, Duration::from_millis(250)).await
}

/// 远端 Hub 的任务不落本机账本：按 show 轮询 Hub 状态，结案/已交付即返回。
async fn wait_task_remote(task_id: &str, budget: Duration) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + budget;
    let placeholder = PathBuf::new();
    loop {
        let shown = request_mutating_async(
            &placeholder,
            TaskToolRequest::Read {
                args: json!({"action":"show","task_id":task_id}),
            },
        )
        .await?;
        let status = shown
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let task = shown.get("task").cloned().unwrap_or(Value::Null);
        let delivery = task
            .pointer("/delivery_state/delivery")
            .and_then(Value::as_str)
            .unwrap_or("");
        // 收尾通过即结束；回到 todo 且已有交付回执也把现状交给等待方。
        if status == "done" || (status == "todo" && delivery == "delivered") {
            let mut reply = json!({
                "phase": "observed",
                "task_id": task_id,
                "status": status,
                "delivery_state": task.get("delivery_state").cloned().unwrap_or(Value::Null),
            });
            for field in ["result", "delivery_result"] {
                if let Some(value) = task.get(field).and_then(Value::as_str) {
                    if !value.is_empty() {
                        reply[field] = json!(value);
                    }
                }
            }
            return Ok(reply);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(json!({
                "phase": "wait_timeout",
                "task_id": task_id,
                "status": "unknown",
                "last_observed_status": status,
                "note": "等待超时，执行状态未知；不会判失败或重派，请按原任务 ID 核对"
            }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_task_with_poll(
    data: &Path,
    task_id: &str,
    budget: Duration,
    poll_every: Duration,
) -> Result<Value, String> {
    use crate::ledger::task::{projected, snapshot_stamp, TaskChanges, TaskStatus};
    use tokio::time::{sleep_until, Instant};

    let deadline = Instant::now() + budget;
    let mut changes = TaskChanges::subscribe(data, task_id);
    loop {
        let stamp = snapshot_stamp(data, task_id);
        let record = projected(data, task_id).ok_or_else(|| format!("找不到任务: {task_id}"))?;
        // 收尾通过即结束；回到 todo 且已有可回读回执的，也把现状交给等待方。
        let settled = match record.status {
            TaskStatus::Done => true,
            TaskStatus::Todo => record.has_delivery(),
            TaskStatus::Doing => false,
        };
        if settled {
            return Ok(observed_task(&record));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(json!({
                "phase": "wait_timeout", "task_id": task_id, "status": "unknown",
                "last_observed_status": record.status.as_str(),
                "note": "等待超时，执行状态未知；不会判失败或重派，请按原任务 ID 核对"
            }));
        }
        // Legacy cards and dependencies can change the projection without touching this snapshot.
        let snapshot_only = !record.dispatch_id.is_empty() && record.depends_on.is_empty();
        drop(record);
        loop {
            tokio::select! {
                _ = changes.changed() => break,
                _ = sleep_until(deadline.min(Instant::now() + poll_every)) => {
                    if Instant::now() >= deadline
                        || !snapshot_only
                        || stamp.is_none()
                        || snapshot_stamp(data, task_id) != stamp
                    {
                        break;
                    }
                }
            }
        }
    }
}

fn observed_task(record: &crate::ledger::task::TaskRecord) -> Value {
    const PREVIEW_CHARS: usize = 512;
    let mut reply = json!({
        "phase": "observed", "task_id": record.id, "status": record.status.as_str(),
        "delivery_state": record.delivery_state(),
    });
    let delivery = record.current_delivery_result();
    let mut truncated_fields = Vec::new();
    for (field, text) in [
        ("result", record.result.as_str()),
        ("delivery_result", delivery),
    ] {
        if text.is_empty() || (field == "delivery_result" && text == record.result) {
            continue;
        }
        let preview = crate::clip_ends(text, PREVIEW_CHARS);
        if preview != text {
            truncated_fields.push(field);
        }
        reply[field] = json!(preview);
    }
    if !truncated_fields.is_empty() {
        reply["truncated_fields"] = json!(truncated_fields);
        reply["detail_hint"] = json!("长字段用 show + detail 按字段读取。");
    }
    reply
}

fn board_tasks(data: &Path, done_limit: Option<usize>) -> Result<Value, String> {
    if !data.exists() {
        return Err(format!("数据目录不存在: {}", data.display()));
    }
    let board = crate::task_ops::board_data(data, done_limit);
    Ok(json!({"phase":"board","board":board}))
}

fn require_non_empty_update(args: &TaskArgs) -> Result<(), String> {
    if args.priority.is_none() && args.resources.is_none() && args.depends_on.is_none() {
        return Err(
            "update 至少需要 priority/resources/depends_on 之一（资源与依赖可用空数组清空）"
                .to_string(),
        );
    }
    Ok(())
}

fn link_task(data: &Path, args: &TaskArgs) -> Result<Value, String> {
    let id = require_task_id(args)?;
    let (task_id, link) = crate::task_ops::link_task(
        data,
        id,
        args.kind.as_deref().unwrap_or_default(),
        args.reference.as_deref().unwrap_or_default(),
        args.open.clone(),
        args.label.clone(),
    )?;
    Ok(json!({
        "phase":"linked",
        "task_id": task_id,
        "kind": link.kind,
        "reference": link.r#ref,
        "open": link.open,
        "label": link.label,
    }))
}

fn request_mutating(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    match resolve_mutating_route(data) {
        TaskRoute::InProcess => {
            let hub = configured_hub().ok_or("当前进程没有 Rumi 连接，rumi_task 不可用")?;
            request(hub, req)
        }
        TaskRoute::HubLocal { owner } => request_from_hub_dispatch(req.with_default_owner(owner)),
        TaskRoute::PreferredHub { data, owner } => {
            let req = req.with_default_owner(owner);
            request_from_data(&data, req)
        }
    }
}

async fn request_mutating_async(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    match resolve_mutating_route(data) {
        TaskRoute::InProcess => {
            let hub = configured_hub().ok_or("当前进程没有 Rumi 连接，rumi_task 不可用")?;
            request_inner(hub, req).await
        }
        TaskRoute::HubLocal { owner } => request_from_hub_dispatch(req.with_default_owner(owner)),
        TaskRoute::PreferredHub { data, owner } => {
            let req = req.with_default_owner(owner);
            request_from_data_async(&data, req).await
        }
    }
}

fn resolve_mutating_route(data: &Path) -> TaskRoute {
    resolve_task_route(
        configured_hub().is_some(),
        hub_dispatch_available(),
        Some(data),
        crate::client::saved_name(),
        crate::data_dir_or_default,
    )
}

impl TaskToolRequest {
    fn with_default_owner(mut self, owner: String) -> Self {
        if owner.trim().is_empty() {
            return self;
        }
        match &mut self {
            TaskToolRequest::Create { from, .. }
            | TaskToolRequest::Reassign { from, .. }
            | TaskToolRequest::Update { from, .. }
            | TaskToolRequest::Control { from, .. }
            | TaskToolRequest::Continue { from, .. } => {
                if from.trim().is_empty() {
                    *from = owner;
                }
            }
            TaskToolRequest::Link { from, .. } => {
                if from.trim().is_empty() {
                    *from = owner;
                }
            }
            TaskToolRequest::Read { .. } => {}
        }
        self
    }
}

fn resolve_task_route<F>(
    has_in_process_connection: bool,
    has_hub_dispatch: bool,
    process_data_dir: Option<&Path>,
    saved_name: Option<String>,
    fallback_data_dir: F,
) -> TaskRoute
where
    F: FnOnce() -> PathBuf,
{
    if has_in_process_connection {
        return TaskRoute::InProcess;
    }
    let owner = saved_name.unwrap_or_else(|| rumi_core::protocol::DEFAULT_SOURCE.to_string());
    if has_hub_dispatch {
        return TaskRoute::HubLocal { owner };
    }
    let data = process_data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback_data_dir);
    TaskRoute::PreferredHub { data, owner }
}

fn request_from_hub_dispatch(req: TaskToolRequest) -> Result<Value, String> {
    let Some(dispatch) = HUB_DISPATCH.lock().unwrap().clone() else {
        return Err("本机 Hub 未就绪，rumi_task 不可用".into());
    };
    dispatch(req)
}

fn request_from_data(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    request(rpc_target(data, "rumi_task 不可用")?, req)
}

async fn request_from_data_async(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    request_inner(rpc_target(data, "rumi_task 不可用")?, req).await
}

fn hub_dispatch_available() -> bool {
    HUB_DISPATCH.lock().unwrap().is_some()
}

/// 已连上外部 Hub：本机账本不是权威，任务解析与读侧都要交给 Hub。
fn remote_hub_only() -> bool {
    configured_hub().is_some() && !hub_dispatch_available()
}

fn request(hub: HubCandidate, req: TaskToolRequest) -> Result<Value, String> {
    super::run_async_in_new_thread(
        "rumi_task 运行时创建失败",
        "rumi_task 线程异常退出",
        move || request_inner(hub, req),
    )
}

async fn request_inner(hub: HubCandidate, req: TaskToolRequest) -> Result<Value, String> {
    tokio::time::timeout(WAIT, async {
        let mut client = Client::connect_silent(&hub.host, hub.port, &hub.token)
            .await
            .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            Some(Ok(_)) => return Err("Hub 未确认 rumi_task 登录".into()),
            Some(Err(error)) => return Err(format!("Hub 登录读取失败：{error}")),
            None => return Err("Hub 已断开，未取得登录回执".into()),
        }
        send_request(&mut client, req).await
    })
    .await
    .map_err(|_| "rumi_task 回执超时，执行状态未知；请先核对原任务，不要重派".to_string())?
}

async fn send_request(client: &mut Client, req: TaskToolRequest) -> Result<Value, String> {
    match req {
        TaskToolRequest::Create {
            text,
            runner,
            to,
            priority,
            resources,
            depends_on,
            dispatch,
            ..
        } => {
            client
                .send(ClientMsg::TaskCreate {
                    text,
                    runner,
                    to,
                    priority,
                    resources,
                    depends_on,
                    dispatch,
                })
                .await
                .map_err(|error| format!("创建任务写出失败：{error}"))?;
            loop {
                match client.recv().await {
                    Some(Ok(ServerMsg::Sys { text, .. })) => {
                        if let Some(payload) = text.strip_prefix(CREATE_RECEIPT_PREFIX) {
                            let value: Value = serde_json::from_str(payload)
                                .map_err(|error| format!("创建任务回执解析失败：{error}"))?;
                            return Ok(value);
                        }
                    }
                    Some(Ok(ServerMsg::Err { message })) => return Err(message),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(format!("创建任务读取失败：{error}")),
                    None => return Err("Hub 已断开，未取得创建回执".into()),
                }
            }
        }
        TaskToolRequest::Reassign {
            task_id,
            runner,
            note,
            from,
        } => {
            client
                .send(ClientMsg::TaskReassign {
                    id: task_id.clone(),
                    runner,
                    note,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("改派写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "reassign").await
        }
        TaskToolRequest::Update {
            task_id,
            priority,
            resources,
            depends_on,
            from,
        } => {
            client
                .send(ClientMsg::TaskUpdate {
                    id: task_id.clone(),
                    priority,
                    resources,
                    depends_on,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("更新调度写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "update").await
        }
        TaskToolRequest::Control {
            task_id,
            action,
            text,
            from,
        } => {
            client
                .send(ClientMsg::TaskControl {
                    id: task_id.clone(),
                    action,
                    text,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("控制写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "control").await
        }
        TaskToolRequest::Link {
            task_id,
            kind,
            reference,
            open,
            label,
            from,
        } => {
            client
                .send(ClientMsg::TaskLink {
                    id: task_id.clone(),
                    kind,
                    reference,
                    open,
                    label,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("挂链接写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "linked").await
        }
        TaskToolRequest::Continue { task_id, text, from } => {
            client
                .send(continue_event(&task_id, &text, &from))
                .await
                .map_err(|error| format!("追加要求写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "continue").await
        }
        TaskToolRequest::Read { args } => {
            let id = rumi_core::protocol::nid();
            client
                .send(ClientMsg::TaskToolRead {
                    id: id.clone(),
                    args,
                })
                .await
                .map_err(|error| format!("任务读请求写出失败：{error}"))?;
            loop {
                match client.recv().await {
                    Some(Ok(ServerMsg::TaskToolReadResult {
                        id: rid,
                        result,
                        error,
                    })) if rid == id => {
                        if let Some(message) = error {
                            return Err(message);
                        }
                        return Ok(result.unwrap_or_else(|| json!({})));
                    }
                    Some(Ok(ServerMsg::Err { message })) => return Err(message),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(format!("任务读回执读取失败：{error}")),
                    None => return Err("Hub 已断开，未取得任务读回执".into()),
                }
            }
        }
    }
}

/// 与 TUI 任务详情页追问同一条线：`ClientMsg::TaskEvent{action: task_continue}` → Hub continue_task。
/// 静默连接上 Hub 原样透传 target（房间连接才改写为连接身份），用它带上操作者 from。
fn continue_event(task_id: &str, text: &str, from: &str) -> ClientMsg {
    ClientMsg::TaskEvent {
        job_id: task_id.to_string(),
        action: crate::task_ops::CONTINUE_ACTION.into(),
        target: from.to_string(),
        result: text.to_string(),
    }
}

async fn wait_simple_sys(client: &mut Client, task_id: &str, phase: &str) -> Result<Value, String> {
    loop {
        match client.recv().await {
            Some(Ok(ServerMsg::Sys { text, .. })) => {
                return Ok(json!({
                    "task_id": task_id,
                    "phase": phase,
                    "status": "running",
                    "note": text
                }));
            }
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("Hub 响应读取失败：{error}")),
            None => return Err("Hub 已断开，未取得操作回执".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_surface_opens_the_whole_catalog() {
        let surface = action_surface(None);
        let all: Vec<&str> = ACTION_CATALOG.iter().map(|spec| spec.name).collect();
        assert_eq!(surface.names(), all);
        assert_eq!(default_advertised_names(), surface.names());
        for spec in ACTION_CATALOG {
            assert!(surface.allows(spec.action), "{}", spec.name);
        }
        assert_eq!(Action::parse(" Cancel ").unwrap(), Action::Cancel);
        assert!(Action::parse("nope").unwrap_err().contains("action enum"));
    }

    #[test]
    fn task_allow_opens_cancel_in_schema_and_runtime() {
        let data = temp_data("surface-open-cancel");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":["rumi_task/show","rumi_task/cancel"]}}}"#,
        )
        .unwrap();
        let schema = Task::parameters_for(Some(&data));
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|value| value == "cancel"));
        let surface = action_surface(Some(&data));
        assert!(surface.allows(Action::Cancel));
        assert!(!surface.allows(Action::Delete));
        // cancel 过了动作面；不存在的卡在查找阶段报错，而不是动作面拒绝。
        let error = prepare(
            &data,
            &json!({"action":"cancel","task_id":"no-such-card","from":"tester"}),
            None,
        )
        .err()
        .unwrap();
        assert!(!error.contains("permissions.task.allow"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn explicit_task_allow_rejects_unlisted_actions_before_any_hub_call() {
        let data = temp_data("surface-only-show");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":["rumi_task/show"]}}}"#,
        )
        .unwrap();
        let schema = Task::parameters_for(Some(&data));
        assert_eq!(schema["properties"]["action"]["enum"], json!(["show"]));
        let error = prepare(&data, &json!({"action":"create","text":"x"}), None)
            .err()
            .unwrap();
        assert!(error.contains("permissions.task.allow"), "{error}");
        assert!(error.contains("当前允许：show"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn broken_task_allow_rejects_every_action() {
        let data = temp_data("surface-broken");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":"not-an-array"}}}"#,
        )
        .unwrap();
        let surface = action_surface(Some(&data));
        assert!(surface.names().is_empty());
        assert!(!surface.allows(Action::Cancel));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn wildcard_or_whole_tool_task_allow_advertises_the_whole_catalog() {
        for allow in [r#"["*"]"#, r#"["rumi_task"]"#, r#"["rumi_task/*"]"#] {
            let data = temp_data("surface-all");
            std::fs::write(
                data.join(crate::config::CONFIG_FILE),
                format!(r#"{{"permissions":{{"task":{{"allow":{allow}}}}}}}"#),
            )
            .unwrap();
            let surface = action_surface(Some(&data));
            assert_eq!(surface.names().len(), ACTION_CATALOG.len(), "{allow}");
            assert!(surface.advertises(Action::Stop), "{allow}");
            assert!(surface.allows(Action::Delete), "{allow}");
            let _ = std::fs::remove_dir_all(&data);
        }
    }

    #[test]
    fn session_handoff_request_distinguishes_create_from_waiting_and_read_only() {
        assert_eq!(
            handoff_request(r#"{"action":" CREATE ","handoff":true}"#),
            Some(true)
        );
        assert_eq!(
            handoff_request(r#"{"action":"create"}"#),
            Some(false)
        );
        assert_eq!(
            handoff_request(r#"{"action":"show","handoff":true}"#),
            None
        );
        assert_eq!(
            handoff_request(r#"{"action":"create","await_result":true}"#),
            None
        );
    }

    /// 升卡是显性入口，不是新通道：promote 与 create 同参时产出同一个 Create 请求。
    #[test]
    fn promote_shares_the_create_channel() {
        let data = temp_data("promote-create-channel");
        let plan = "计划一条：核对只读取证链路并落报告";
        let args = json!({
            "action": "promote",
            "text": plan,
            "assignee": "workerone",
            "depends_on": ["1a2843f5443-1de"],
        });
        let PreparedTask::Mutate(req, reply) = prepare(&data, &args, None).unwrap() else {
            panic!("promote 应走建卡通道");
        };
        assert!(matches!(reply, TaskReply::Create { await_result: false }));
        let create_args = json!({
            "action": "create",
            "text": plan,
            "assignee": "workerone",
            "depends_on": ["1a2843f5443-1de"],
        });
        let PreparedTask::Mutate(create_req, _) = prepare(&data, &create_args, None).unwrap()
        else {
            panic!("create 应走建卡通道");
        };
        let promote_fields = match req {
            TaskToolRequest::Create { text, runner, to, priority, resources, depends_on, from, dispatch } => {
                (text, runner, to, priority, resources, depends_on, from, dispatch)
            }
            _ => panic!("promote 应复用 Create 请求"),
        };
        let create_fields = match create_req {
            TaskToolRequest::Create { text, runner, to, priority, resources, depends_on, from, dispatch } => {
                (text, runner, to, priority, resources, depends_on, from, dispatch)
            }
            _ => panic!("create 应产出 Create 请求"),
        };
        assert_eq!(promote_fields, create_fields);
        assert_eq!(promote_fields.0, plan);
        assert_eq!(promote_fields.1, "workerone");
        // await_result 与 create 同口径。
        let awaited = json!({
            "action": "promote",
            "text": plan,
            "assignee": "workerone",
            "await_result": true,
        });
        let PreparedTask::Mutate(_, reply) = prepare(&data, &awaited, None).unwrap() else {
            panic!("promote 应走建卡通道");
        };
        assert!(matches!(reply, TaskReply::Create { await_result: true }));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn promote_requires_text_but_assignee_is_optional() {
        let data = temp_data("promote-validation");
        let error = prepare(
            &data,
            &json!({"action":"promote","assignee":"workerone"}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("promote 需要非空 text"), "{error}");
        // 缺省 assignee 交给 Hub 自动路由，不再报错。
        assert!(matches!(
            prepare(&data, &json!({"action":"promote","text":"x"}), None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _)) if runner.is_empty()
        ));
        let error = prepare(
            &data,
            &json!({"action":"promote","text":"x","assignee":"workerone","await_result":true,"handoff":true}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("await_result"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn promote_is_advertised_gated_and_handoff_aware() {
        let schema = Task::parameters_for(None);
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|value| value == "promote"));
        assert!(schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("promote: text[/assignee]（会话内一条计划升成卡）"));
        assert_eq!(
            handoff_request(r#"{"action":"promote","handoff":true}"#),
            Some(true)
        );
        assert_eq!(handoff_request(r#"{"action":"promote"}"#), Some(false));
        assert_eq!(
            handoff_request(r#"{"action":"promote","await_result":true}"#),
            None
        );
        // allow 名单只开 create 时，promote 在动作面被拒，不发任何建卡请求。
        let data = temp_data("promote-gated");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":["rumi_task/create"]}}}"#,
        )
        .unwrap();
        let error = prepare(
            &data,
            &json!({"action":"promote","text":"x","assignee":"workerone"}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("permissions.task.allow"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn task_legacy_list_requests_still_work() {
        let data = temp_data("legacy-list");
        assert!(execute(&data, &json!({"action": "list", "status": "all"}), None).is_ok());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn task_link_receipt_matches_the_saved_link() {
        let data = temp_data("link-receipt");
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "link-card".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut args = json!({
            "action": "link",
            "task_id": "link-card",
            "kind": " NOTE ",
            "reference": " plan.md ",
            "open": " https://example.test/plan?token=placeholder ",
            "label": " Plan ",
        });
        let receipt = execute(&data, &args, None).unwrap();
        assert_eq!(execute(&data, &args, None).unwrap(), receipt);
        args["open"] = json!("  ");
        assert!(execute(&data, &args, None).is_err());

        let record = crate::ledger::task::load(&data, "link-card").unwrap();
        let [link] = record.external_links.as_slice() else {
            panic!("expected exactly one saved link");
        };
        assert_eq!(link.open, "https://example.test/plan");
        assert_eq!(
            receipt,
            json!({
                "phase": "linked",
                "task_id": record.id,
                "kind": link.kind,
                "reference": link.r#ref,
                "open": link.open,
                "label": link.label,
            })
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn task_create_rejects_retired_dispatch_field() {
        let data = temp_data("generic-create");
        let mut create = json!({
            "action": "create",
            "text": "整理文件",
            "assignee": "workerone",
            "dispatch": {
                "input": {"reference": "fixtures/orders.csv", "version": "v2"},
                "output": {"reference": "reports/orders.csv", "subject": "首行"}
            }
        });
        assert!(matches!(
            prepare(&data, &create, None),
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Create {
                    dispatch: Some(_),
                    ..
                },
                _,
            ))
        ));
        create["dispatch"]["output"]["store_session"] = json!({});
        assert!(execute(&data, &create, None)
            .unwrap_err()
            .contains("unknown field `store_session`"));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn task_create_keeps_hub_receipt_when_an_open_card_has_the_same_title() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("same-title-create");
        let title = "[用户] 整理文件";
        save(
            &data,
            &TaskRecord {
                id: "other-card".into(),
                title: title.into(),
                dispatch_id: "other-dispatch".into(),
                status: TaskStatus::Todo,
                ..Default::default()
            },
        )
        .unwrap();
        let args = json!({
            "action": "create",
            "text": title,
            "assignee": "workerone"
        });
        for receipt in [
            json!({"phase": "created", "task_id": "new-card"}),
            json!({
                "phase": "duplicate", "task_id": "matching-card",
                "duplicate_of": "matching-card", "duplicate_hint": "先 show 该卡判断续跑"
            }),
        ] {
            let PreparedTask::Mutate(_, reply) = prepare(&data, &args, None).unwrap() else {
                panic!("create must go to the Hub");
            };
            assert_eq!(reply.finish(receipt.clone()), receipt);
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn continue_builds_the_same_task_event_as_tui_followup() {
        let data = temp_data("continue-event");
        write_task(&data, "cont-1", "smc", "workerone");
        let PreparedTask::Mutate(req, reply) = prepare(
            &data,
            &json!({"action":"continue","task_id":"cont-1","text":" 补充：只看最近一周 "}),
            None,
        )
        .unwrap()
        else {
            panic!("continue 应走变更通道");
        };
        let TaskToolRequest::Continue { task_id, text, from } = req else {
            panic!("continue 请求形态不对");
        };
        assert_eq!(task_id, "cont-1");
        assert_eq!(text, "补充：只看最近一周");
        // 缺省 from 沿用原提出人；显式 from 原样保留。
        assert_eq!(from, "smc");
        assert!(matches!(reply, TaskReply::Forward));
        let PreparedTask::Mutate(TaskToolRequest::Continue { from, .. }, _) = prepare(
            &data,
            &json!({"action":"continue","task_id":"cont-1","text":"x","from":"operator"}),
            None,
        )
        .unwrap()
        else {
            panic!("continue 应走变更通道");
        };
        assert_eq!(from, "operator");
        // 与 TUI 追问同一条线：TaskEvent{action: task_continue}，target 带身份、result 带正文。
        let ClientMsg::TaskEvent { job_id, action, target, result } =
            continue_event("cont-1", "补充：只看最近一周", "smc")
        else {
            panic!("continue 应发 TaskEvent");
        };
        assert_eq!(job_id, "cont-1");
        assert_eq!(action, "task_continue");
        assert_eq!(action, crate::task_ops::CONTINUE_ACTION);
        assert_eq!(target, "smc");
        assert_eq!(result, "补充：只看最近一周");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn continue_requires_task_id_and_nonempty_text() {
        let data = temp_data("continue-validation");
        write_task(&data, "cont-1", "smc", "workerone");
        let error = prepare(&data, &json!({"action":"continue","text":"x"}), None)
            .err()
            .unwrap();
        assert!(error.contains("task_id 不能为空"), "{error}");
        let error = prepare(
            &data,
            &json!({"action":"continue","task_id":"  ","text":"x"}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("task_id 不能为空"), "{error}");
        for args in [
            json!({"action":"continue","task_id":"cont-1"}),
            json!({"action":"continue","task_id":"cont-1","text":"   "}),
            json!({"action":"continue","task_id":"cont-1","text":null}),
        ] {
            let error = prepare(&data, &args, None).err().unwrap();
            assert!(error.contains("continue 需要非空 text"), "{error}");
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn continue_rejects_a_done_card_and_points_to_create() {
        let data = temp_data("continue-done");
        write_task(&data, "cont-done", "smc", "workerone");
        let mut record = crate::ledger::task::load(&data, "cont-done").unwrap();
        record.status = crate::ledger::task::TaskStatus::Done;
        crate::ledger::task::save(&data, &record).unwrap();
        let error = prepare(
            &data,
            &json!({"action":"continue","task_id":"cont-done","text":"再加一条"}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("已收尾"), "{error}");
        assert!(error.contains("create"), "{error}");
        // 未收尾（todo/doing）放行；Hub 侧 continue_task 语义不在这里改。
        for status in [
            crate::ledger::task::TaskStatus::Todo,
            crate::ledger::task::TaskStatus::Doing,
        ] {
            record.status = status;
            crate::ledger::task::save(&data, &record).unwrap();
            assert!(prepare(
                &data,
                &json!({"action":"continue","task_id":"cont-done","text":"再加一条"}),
                None,
            )
            .is_ok());
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn continue_is_advertised_and_gated_by_the_same_allow_list() {
        // 默认动作面广告 continue，解析与其他动作同口径（大小写/空白）。
        assert_eq!(Action::parse(" Continue ").unwrap(), Action::Continue);
        assert!(action_surface(None).allows(Action::Continue));
        let schema = Task::parameters_for(None);
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|value| value == "continue"));
        assert!(schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("continue: task_id/text"));
        // 名单只开 show 时拒；开了 rumi_task/continue 就放行到任务解析。
        let data = temp_data("continue-gated");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":["rumi_task/show"]}}}"#,
        )
        .unwrap();
        let error = prepare(
            &data,
            &json!({"action":"continue","task_id":"x","text":"y"}),
            None,
        )
        .err()
        .unwrap();
        assert!(error.contains("permissions.task.allow"), "{error}");
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"task":{"allow":["rumi_task/continue"]}}}"#,
        )
        .unwrap();
        let schema = Task::parameters_for(Some(&data));
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert_eq!(actions, &[json!("continue")]);
        write_task(&data, "cont-gate", "smc", "workerone");
        assert!(matches!(
            prepare(
                &data,
                &json!({"action":"continue","task_id":"cont-gate","text":"y"}),
                None,
            ),
            Ok(PreparedTask::Mutate(TaskToolRequest::Continue { .. }, _))
        ));
        std::fs::remove_dir_all(&data).unwrap();
    }

    fn temp_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-task-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn show_keeps_current_state_without_returning_long_history() {
        use crate::ledger::task::{save, TaskRecord};
        use rumi_core::protocol::TaskStep;

        let data = temp_data("show-summary");
        let history = "历史\n".repeat(6000);
        let record = TaskRecord {
            id: "show-summary".into(),
            runner: "workerone".into(),
            jobs: vec!["job-summary".into()],
            last_reassign: Some(crate::ledger::task::ReassignReceipt {
                runner: "mac".into(),
                error: Some("请先停止任务再改派".into()),
                at_ms: 1,
            }),
            cursor: 2,
            steps: (1..=20)
                .map(|n| TaskStep {
                    n,
                    title: format!("步骤 {n}"),
                    summary: history.clone(),
                    ..Default::default()
                })
                .collect(),
            events: vec![TaskStep {
                summary: history.clone(),
                ..Default::default()
            }],
            result: history,
            ..Default::default()
        };
        assert!(record.result.len() > 37_000);
        save(&data, &record).unwrap();
        let reply = execute(&data, &json!({"action":"show", "task_id":record.id}), None).unwrap();
        assert!(reply.to_string().len() <= SHOW_MAX_BYTES);
        assert_eq!(reply["phase"], "shown");
        assert_eq!(reply["task"]["runner"], "workerone");
        assert_eq!(reply["task"]["latest_job_id"], "job-summary");
        assert_eq!(
            reply["task"]["last_reassign"]["error"],
            "请先停止任务再改派"
        );
        assert_eq!(reply["task"]["step_count"], 20);
        assert_eq!(reply["task"]["steps"][0]["n"], 2);
        assert_eq!(reply["task"]["event_count"], 1);
        assert!(reply["task"].get("events").is_none());
        assert!(reply["truncated_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("result")));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn show_detail_pages_round_trip_utf8_and_json() {
        use crate::ledger::task::{save, TaskRecord};
        use rumi_core::protocol::TaskStep;

        let data = temp_data("show-detail");
        let record = TaskRecord {
            id: "show-detail".into(),
            result: format!("起{}", "终\"\\\n\u{0000}".repeat(800)),
            events: vec![TaskStep {
                summary: "回报".repeat(600),
                ..Default::default()
            }],
            ..Default::default()
        };
        save(&data, &record).unwrap();
        for (field, format, expected) in [
            ("result", "text", record.result.clone()),
            ("events", "json", json!(record.events).to_string()),
        ] {
            let mut offset = 0;
            let mut combined = String::new();
            loop {
                let args = json!({
                    "action":"show", "task_id":record.id, "detail":field, "offset":offset,
                });
                let reply = execute_async(&data, &args, None).await.unwrap();
                assert!(reply.to_string().len() <= SHOW_MAX_BYTES);
                assert_eq!(reply["format"], format);
                combined.push_str(reply["content"].as_str().unwrap());
                match reply["next_offset"].as_u64() {
                    Some(next) => {
                        assert!(next > offset);
                        offset = next;
                    }
                    None => break,
                }
            }
            assert_eq!(combined, expected);
        }
        let error = execute(
            &data,
            &json!({"action":"show", "task_id":record.id, "detail":"result", "offset":1}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("next_offset"));
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// 极简化建卡：一句目标＋执行器即可建卡，不再要求 dispatch/acceptance。
    #[test]
    fn create_with_goal_only_is_accepted() {
        let data = temp_data("goal-only-create");
        let PreparedTask::Mutate(req, _) = prepare(
            &data,
            &json!({"action":"create","text":"只跑个命令","assignee":"workerone"}),
            None,
        )
        .expect("目标＋执行器就该放行")
        else {
            panic!("create 应进入派单请求");
        };
        assert!(matches!(
            req,
            TaskToolRequest::Create { dispatch: None, .. }
        ));
        assert!(
            crate::ledger::task::list(&data).is_empty(),
            "prepare 只做参数校验，落卡由 Hub 负责"
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn delegated_create_defaults_to_hub_auto_routing() {
        let data = temp_data("missing-assignee");
        let mut args = json!({
            "action": "create",
            "text": "生成清单"
        });
        // 不显式指定执行器：runner 留空，由 Hub 按能力与在线状态自动路由。
        assert!(matches!(
            prepare(&data, &args, None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _)) if runner.is_empty()
        ));
        args["assignee"] = json!("workerone");
        assert!(matches!(
            prepare(&data, &args, None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _))
                if runner == "workerone"
        ));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn dispatch_adapter_does_not_depend_on_assignee_name() {
        let data = temp_data("explicit-dispatch-adapter");
        let mut args = json!({
            "action": "create",
            "assignee": "test-executor",
            "text": "生成任务书",
            "dispatch": {
                "input": {"reference": "fixture", "version": "v1"},
                "output": {"reference": "task.md", "subject": "交付物清单"}
            }
        });
        assert!(matches!(
            prepare(&data, &args, None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { dispatch: Some(spec), .. }, _))
                if spec.executor.is_none()
        ));
        args["dispatch"]["executor"] = json!("retired-v1");
        assert_eq!(
            prepare(&data, &args, None).err().as_deref(),
            Some(crate::ledger::task::RETIRED_ADAPTER)
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_timeout_does_not_mutate_card_and_late_delivery_is_observable() {
        use crate::ledger::task::{load, on_job, save, JobEvent, TaskRecord, TaskStatus};
        let data = temp_data("wait-timeout");
        let id = "1a25watch-1";
        let card = TaskRecord {
            id: id.into(),
            status: TaskStatus::Doing,
            ..Default::default()
        };
        save(&data, &card).unwrap();
        // save() 会补齐创建时间；以落盘快照为基线，验证 wait 不改卡。
        let card = load(&data, id).unwrap();
        let receipt = wait_task(&data, id, Duration::ZERO).await.unwrap();
        assert_eq!(receipt["status"], "unknown");
        assert_eq!(receipt["task_id"], id);
        assert_eq!(load(&data, id).unwrap(), card);
        assert!(
            execute_async(&data, &json!({"action": "wait", "task_id": id}), Some(id))
                .await
                .unwrap_err()
                .contains("不能等待自己")
        );
        on_job(
            &data,
            &JobEvent {
                id,
                phase: "done",
                kind: "managed_task",
                result: "已回报",
                ..Default::default()
            },
        )
        .unwrap();
        // 执行 done 不直接结案：卡停 doing 等收尾判断，wait 继续等而不提前交回执。
        let receipt = wait_task(&data, id, Duration::ZERO).await.unwrap();
        assert_eq!(receipt["status"], "unknown");
        assert_eq!(receipt["last_observed_status"], "doing");
        let mut card = load(&data, id).unwrap();
        assert!(crate::ledger::task::apply_verdict(
            &mut card,
            crate::ledger::task::FinalizeVerdict { done: true, gaps: vec![], owner_gaps: vec![] },
        ));
        save(&data, &card).unwrap();
        let receipt = execute_async(&data, &json!({"action": "wait", "task_id": id}), None)
            .await
            .unwrap();
        assert_eq!(receipt["status"], "done");
        assert!(receipt["result"].as_str().unwrap().contains("已回报"));
        assert_eq!(receipt["delivery_state"]["execution_delivered"], id);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_wakes_all_observers_after_a_local_status_is_saved() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-local-wakeup");
        let record = TaskRecord {
            id: "await-local".into(),
            status: TaskStatus::Doing,
            dispatch_id: "dispatch".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let slow = Duration::from_secs(10);
        let mut wait = std::pin::pin!(async {
            tokio::join!(
                wait_task_with_poll(&data, &record.id, slow, slow),
                wait_task_with_poll(&data, &record.id, slow, slow)
            )
        });
        tokio::select! {
            biased;
            _ = &mut wait => panic!("running task must not be reported as settled"),
            _ = std::future::ready(()) => {}
        }
        let mut settled = record.clone();
        settled.status = TaskStatus::Done;
        settled.result = "已收尾".into();
        save(&data, &settled).unwrap();
        let (first, second) = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("local save should wake both observers before polling");
        for reply in [first.unwrap(), second.unwrap()] {
            assert_eq!(reply["status"], "done");
            assert_eq!(reply["result"], settled.result);
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_observes_external_snapshot_replacements_without_a_wakeup() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-external-replace");
        let record = TaskRecord {
            id: "await-external".into(),
            status: TaskStatus::Doing,
            dispatch_id: "dispatch".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let mut wait = std::pin::pin!(wait_task_with_poll(
            &data,
            &record.id,
            Duration::from_secs(10),
            Duration::from_millis(10),
        ));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("running task must not be reported as settled"),
            _ = std::future::ready(()) => {}
        }
        let mut settled = record.clone();
        settled.status = TaskStatus::Done;
        settled.result = "进程外写入的收尾回执".into();
        let tmp = data.join("log/task/external.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&settled).unwrap()).unwrap();
        std::fs::rename(tmp, data.join("log/task/await-external.json")).unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("external replacement should still be observed by polling")
            .unwrap();
        assert_eq!(reply["status"], "done");
        assert_eq!(reply["result"], settled.result);
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// 前置未 done 时本卡停在 todo 等待：依赖注记不是交付，wait 不得提前收口。
    #[tokio::test]
    async fn wait_keeps_waiting_while_a_dependency_is_pending() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-dependency");
        let prerequisite = TaskRecord {
            id: "await-prerequisite".into(),
            status: TaskStatus::Doing,
            ..Default::default()
        };
        let record = TaskRecord {
            id: "await-dependent".into(),
            status: TaskStatus::Todo,
            dispatch_id: "dispatch".into(),
            depends_on: vec![prerequisite.id.clone()],
            ..Default::default()
        };
        save(&data, &prerequisite).unwrap();
        save(&data, &record).unwrap();
        let reply = wait_task_with_poll(
            &data,
            &record.id,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(reply["phase"], "wait_timeout");
        assert_eq!(reply["last_observed_status"], "todo");
        // 依赖注记只进读侧投影，不改卡。
        let stored = crate::ledger::task::load(&data, &record.id).unwrap();
        assert!(stored.result.is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn create_cannot_request_both_wait_and_handoff() {
        let data = temp_data("create-await-conflict");
        for args in [
            json!({"action": "create", "await_result": true, "handoff": true}),
            json!({"action": "show", "await_result": true}),
        ] {
            let Err(error) = prepare(&data, &args, None) else {
                panic!("invalid await_result reached dispatch");
            };
            assert!(error.contains("await_result"));
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn create_observation_preserves_creation_evidence_on_timeout_or_wait_error() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("create-await-receipt");
        let id = "await-card";
        let created = json!({
            "phase": "created", "task_id": id, "dispatch_id": "initial", "status": "todo"
        });
        let reply = TaskReply::Create { await_result: true };
        assert_eq!(reply.awaited_task_id(&created), Some(id));
        assert!(reply
            .awaited_task_id(&json!({"phase": "reused", "task_id": id}))
            .is_none());

        let mut missing = created.clone();
        attach_observation(&mut missing, id, wait_task(&data, id, Duration::ZERO).await);
        assert_eq!(missing["observation"]["phase"], "wait_error");
        assert_eq!(created_id(&missing.to_string()).as_deref(), Some(id));

        save(
            &data,
            &TaskRecord {
                id: id.into(),
                status: TaskStatus::Doing,
                ..Default::default()
            },
        )
        .unwrap();
        let mut timed_out = created;
        attach_observation(&mut timed_out, id, wait_task(&data, id, Duration::ZERO).await);
        assert_eq!(timed_out["observation"]["phase"], "wait_timeout");
        assert_eq!(created_id(&timed_out.to_string()).as_deref(), Some(id));
        assert_eq!(
            crate::ledger::task::load(&data, id).unwrap().status,
            TaskStatus::Doing
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_returns_a_bounded_current_delivery_preview() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-delivery-preview");
        let record = TaskRecord {
            id: "wait-card".into(),
            status: TaskStatus::Todo,
            result: "已停止，回执可回读".into(),
            dispatch_id: "current".into(),
            delivery_job: "runner-job".into(),
            delivery_result: format!("report.csv\n{}\n完成", "交付内容".repeat(512)),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let reply = wait_task(&data, &record.id, Duration::ZERO).await.unwrap();
        assert_eq!(reply["status"], "todo");
        assert_eq!(reply["result"], record.result);
        let delivery = reply["delivery_result"].as_str().unwrap();
        assert!(delivery.starts_with("report.csv"));
        assert!(delivery.ends_with("完成"));
        assert!(delivery.len() < record.delivery_result.len());
        assert_eq!(reply["truncated_fields"], json!(["delivery_result"]));
        assert_eq!(reply["delivery_state"]["execution_delivered"], "runner-job");
        std::fs::remove_dir_all(&data).unwrap();
    }

    fn write_task(data: &Path, id: &str, from: &str, runner: &str) {
        let rec = crate::ledger::task::TaskRecord {
            id: id.into(),
            source: crate::ledger::task::TaskSource {
                from: from.into(),
                ..Default::default()
            },
            runner: runner.into(),
            ..Default::default()
        };
        crate::ledger::task::save(data, &rec).expect("写任务记录");
    }

    #[test]
    fn control_from_prefers_agent_runner_from_task_ctx() {
        let data = temp_data("control-from-task-ctx");
        write_task(&data, "t1", "smc", "workerone");
        write_task(&data, "ctx1", "smc", "rumi");
        let from = resolve_control_from(&data, "t1", None, Some("ctx1")).expect("应取 runner");
        assert_eq!(from, "rumi");
    }

    #[test]
    fn control_from_unwraps_device_target_runner() {
        let data = temp_data("control-from-device-target");
        write_task(&data, "t1", "smc", "workerone");
        write_task(&data, "ctx1", "smc", "smc/MBP/rumi");
        let from = resolve_control_from(&data, "t1", None, Some("ctx1")).expect("应取 agent 名");
        assert_eq!(from, "rumi");
    }

    #[test]
    fn control_from_keeps_explicit_from() {
        let data = temp_data("control-from-explicit");
        write_task(&data, "t1", "smc", "workerone");
        write_task(&data, "ctx1", "smc", "rumi");
        let from = resolve_control_from(&data, "t1", Some("operator".into()), Some("ctx1"))
            .expect("显式 from 应优先");
        assert_eq!(from, "operator");
    }

    #[test]
    fn task_route_prefers_in_process_connection() {
        let route = resolve_task_route(true, true, Some(Path::new("/tmp/ignored")), None, || {
            PathBuf::from("/tmp/fallback")
        });
        assert_eq!(route, TaskRoute::InProcess);
    }

    #[test]
    fn task_route_prefers_hub_dispatch_with_saved_owner() {
        let route = resolve_task_route(
            false,
            true,
            Some(Path::new("/tmp/ignored")),
            Some("mac".into()),
            || PathBuf::from("/tmp/fallback"),
        );
        assert_eq!(
            route,
            TaskRoute::HubLocal {
                owner: "mac".into()
            }
        );
    }

    #[test]
    fn task_route_uses_default_owner_without_saved_name() {
        let route = resolve_task_route(
            false,
            true,
            Some(Path::new("/tmp/ignored")),
            None,
            || PathBuf::from("/tmp/fallback"),
        );
        assert_eq!(
            route,
            TaskRoute::HubLocal {
                owner: rumi_core::protocol::DEFAULT_SOURCE.to_string()
            }
        );
    }

    #[test]
    fn task_route_uses_process_data_before_fallback() {
        let route = resolve_task_route(
            false,
            false,
            Some(Path::new("/tmp/process-data")),
            Some("mac".into()),
            || panic!("fallback should not run when process data exists"),
        );
        assert_eq!(
            route,
            TaskRoute::PreferredHub {
                data: PathBuf::from("/tmp/process-data"),
                owner: "mac".into()
            }
        );
    }

    #[test]
    fn task_route_falls_back_to_cli_data_dir_when_process_data_missing() {
        let route = resolve_task_route(false, false, None, Some("mac".into()), || {
            PathBuf::from("/tmp/fallback-data")
        });
        assert_eq!(
            route,
            TaskRoute::PreferredHub {
                data: PathBuf::from("/tmp/fallback-data"),
                owner: "mac".into()
            }
        );
    }
    #[test]
    fn read_in_serves_list_and_board_from_hub_data() {
        let data = temp_data("read-in");
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "card-list".into(),
                title: "列表卡".into(),
                status: crate::ledger::task::TaskStatus::Todo,
                ..Default::default()
            },
        )
        .unwrap();
        let listed = execute_read_in(&data, &json!({"action":"list"})).unwrap();
        assert_eq!(listed["phase"], "listed");
        assert!(listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == "card-list"));
        let board = execute_read_in(&data, &json!({"action":"board"})).unwrap();
        assert_eq!(board["phase"], "board");
        assert!(execute_read_in(&data, &json!({"action":"create","text":"x"})).is_err());
        let _ = std::fs::remove_dir_all(&data);
    }

}
