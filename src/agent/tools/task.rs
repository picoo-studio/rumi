//! 任务工具层：复用 `task_ops` 的读取投影与请求编码，不反向依赖 CLI 分发流程。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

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

/// 测试里装/清全局 HUB_DISPATCH 时共用的串行锁（tokio Mutex 以便 rig_loop 异步测试跨 await 持有）。
#[cfg(test)]
pub(crate) fn hub_dispatch_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Clone)]
pub(crate) enum TaskToolRequest {
    Create {
        text: String,
        runner: String,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        from: String,
        dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
        agent_driver: Option<rumi_core::protocol::AgentDriverSpec>,
        /// 开卡这一轮所属的来源会话与定位；Hub 记到卡上，任务开场按它回读会话、回程按它投递。
        origin: crate::ledger::task::TaskOrigin,
        /// 建卡时要绑定的项目口径作用域；空则沿用任务已有 project，并始终叠加 global。
        decision_scope: String,
    },
    /// 向已有卡追加要求：在跑就投递，没在跑先并入要求再重启，不新建卡。
    Continue {
        task_id: String,
        text: String,
        from: String,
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
    /// 登记/更新/清除任务卡上的通用异步复查信息。
    Defer {
        task_id: String,
        deferred: Option<crate::ledger::task::DeferredFollowUpInput>,
        from: String,
    },
    Control {
        task_id: String,
        action: TaskAction,
        /// 只给 stop 用：结案理由，写进任务结果；不传就保持原结果。
        text: Option<String>,
        from: String,
    },
    /// 只读动作转发：由 Hub 侧账本执行，供会话读 list/board/show。
    Read { args: Value },
    /// 带会话身份的只读转发：Hub 侧账本按 Access 裁剪并回答 board/show/tasks。
    ReadAccess {
        access: super::task_read::Access,
        args: Value,
    },
    /// 挂外部链接；经 Hub 账本写入，不在客户端本地写。
    Link {
        task_id: String,
        kind: String,
        reference: String,
        open: Option<String>,
        label: Option<String>,
        from: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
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
    Defer,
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
    ActionSpec { action: Action::Continue, name: "continue", label: "补要求", usage: "task_id+要补的要求（在跑就投递、没在跑先并入再重启，不新建卡）" },
    ActionSpec { action: Action::Defer, name: "defer", label: "复查", usage: "task_id+deferred（登记；clear_deferred 清除）" },
];

impl Action {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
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
pub(crate) struct TaskArgs {
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) confirm: bool,
    #[serde(default)]
    pub(crate) handoff: bool,
    #[serde(default)]
    pub(crate) await_result: bool,
    #[serde(default)]
    pub(crate) task_id: Option<String>,
    #[serde(default)]
    pub(crate) detail: Option<ShowDetail>,
    #[serde(default)]
    pub(crate) offset: Option<usize>,
    #[serde(default)]
    pub(crate) text: Option<String>,
    #[serde(default)]
    pub(crate) dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
    #[serde(default)]
    pub(crate) agent_driver: Option<rumi_core::protocol::AgentDriverSpec>,
    #[serde(default)]
    pub(crate) assignee: Option<String>,
    /// 兼容字段：不在 schema 里下发，只做旧输入解析。
    #[serde(default)]
    pub(crate) runner: Option<String>,
    /// 旧验收项兼容解析（reach assign 仍会转交）：不再作门禁，并入目标正文。
    #[serde(default)]
    pub(crate) acceptance: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) priority: Option<i32>,
    #[serde(default)]
    pub(crate) resources: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) depends_on: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) decision_scope: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) done_limit: Option<usize>,
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) reference: Option<String>,
    #[serde(default)]
    pub(crate) open: Option<String>,
    #[serde(default)]
    pub(crate) label: Option<String>,
    #[serde(default)]
    pub(crate) from: Option<String>,
    /// list 的状态筛选；不传只看活跃任务。
    #[serde(default)]
    pub(crate) status: Option<String>,
    /// list 是否连软删卡（deleted=true）一起列出。
    #[serde(default)]
    pub(crate) include_deleted: Option<bool>,
    /// 通用异步复查描述；仅 action=defer 使用。
    #[serde(default)]
    pub(crate) deferred: Option<crate::ledger::task::DeferredFollowUpInput>,
    #[serde(default)]
    pub(crate) clear_deferred: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShowDetail {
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

pub(crate) fn show_detail_schema() -> Value {
    json!({
        "type":"string","enum":["title","goal","steps","events","links","delivery_state","delivery_result","dispatch","result"],
        "description":prompt::DETAIL
    })
}

impl Task {
    fn parameters_with_surface(surface: &ActionSurface) -> Value {
        json!({
            "type":"object","additionalProperties":false,"required":["action"],
            "properties":{
                "action":{
                    "type":"string","enum":surface.names(),
                    "description":prompt::action_description(&surface.usage_entries())
                },
                "task_id":{"type":"string"},
                "confirm":{"type":"boolean","description":prompt::CONFIRM},
                "handoff":{"type":"boolean","description":prompt::HANDOFF},
                "await_result":{"type":"boolean","description":prompt::AWAIT_RESULT},
                "text":{"type":"string"},
                "agent_driver":{
                    "type":"object","additionalProperties":false,"properties":{
                        "name":{"type":"string","enum":["dsh","copilot"],"description":"外部编码 Agent 驱动名；改代码/测试/仓库文件默认用 dsh，用户点名 Copilot 用 copilot，非编码任务或用户明确要 Rumi 自己做才省略"},
                        "cwd":{"type":"string","description":"可选执行工作目录；缺省沿用执行端当前任务 cwd"}
                    },
                    "required":["name"],"description":"仅 create；选择 DSH/Copilot 之类的外部 Agent 脚本驱动，不新增执行器或任务状态"
                },
                "assignee":{"type":"string","description":prompt::ASSIGNEE},
                "depends_on":{"type":"array","items":{"type":"string"},"description":prompt::DEPENDS_ON},
                "decision_scope":{"type":"string","description":prompt::DECISION_SCOPE},
                "dispatch":{
                    "type":"object","additionalProperties":false,"required":["input","output"],
                    "properties":{
                        "input":{"type":"object","additionalProperties":false,"required":["reference","version"],
                            "properties":{"reference":{"type":"string"},"version":{"type":"string"}}},
                        "output":{"type":"object","additionalProperties":false,"required":["reference","subject"],
                            "properties":{"reference":{"type":"string","description":prompt::OUTPUT_REFERENCE},"subject":{"type":"string"}}}
                    }
                },
                "deferred":{
                    "type":"object","additionalProperties":false,
                    "required":["work_id","check_tool","done_when","interval_sec"],
                    "description":"仅 defer；外部异步工作的复查协议。到点后调度器续跑同一张任务卡执行检查，任务仍沿用三态，不新增状态。deadline_sec 与 max_checks 至少设置一项（首次登记建议按事情本身给上限）。",
                    "properties":{
                        "work_id":{"type":"string","description":"外部工作标识（如会话号/作业号），同一 work_id 续登记会保留已检查次数"},
                        "check_tool":{"type":"string","description":"复查时调用的已授权工具名，例如 mcp_aide_get_session"},
                        "check_args":{"type":"object","description":"传给 check_tool 的参数对象","additionalProperties":true},
                        "done_when":{"type":"string","description":"什么状态算完成；不能只说稍后再看"},
                        "result_hint":{"type":"string","description":"完成后从哪里取最终结果/产物"},
                        "interval_sec":{"type":"integer","minimum":1,"description":"多久后安排下一次复查（秒）"},
                        "deadline_sec":{"type":"integer","minimum":0,"description":"最晚等待秒数；省略或传 0 沿用同一 work_id 原有截止"},
                        "max_checks":{"type":"integer","minimum":0,"maximum":1000,"description":"最多复查次数；省略或传 0 沿用同一 work_id 原有上限"},
                        "on_blocked":{"type":"string","description":"遇到阻塞时怎么回来：需要的授权/默认动作/交给谁"}
                    }
                },
                "clear_deferred":{"type":"boolean","description":"仅 defer；完成、受阻或转人工时清除本卡复查信息，不能和 deferred 同传"},
                "detail":show_detail_schema(),
                "offset":{"type":"integer","minimum":0,"description":prompt::OFFSET}
            }
        })
    }

    /// schema 的动作面从 action 目录派生，随外层配置变化；dir=None 用默认面。
    pub(crate) fn parameters_for(dir: Option<&Path>) -> Value {
        Self::parameters_with_surface(&action_surface(dir))
    }

    /// 一次读取动作面，同时生成描述与参数 schema，避免同一轮重复解析配置。
    pub(crate) fn schema_for(dir: Option<&Path>) -> (String, Value) {
        let surface = action_surface(dir);
        let description = prompt::tool_description(&surface.labels(), surface.advertises(Action::Wait));
        (description, Self::parameters_with_surface(&surface))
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


/// 带来源会话标识的任务工具调用：对话轮里开卡时把来源会话记到卡上。
pub(super) async fn call_async_task_from(
    args: &Value,
    task_ctx: Option<&str>,
    origin: Option<&crate::ledger::task::TaskOrigin>,
) -> Result<Value, String> {
    execute_async_with_origin(&crate::data_dir_or_default(), args, task_ctx, origin).await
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

/// 会话线单轮预算耗尽或首轮判成长任务时，把剩余工作交给后台任务线：按当前会话轮建卡。
/// 成功返回卡号；失败返回原因，由调用方回落给用户的自然文案。
pub(crate) async fn session_handoff_create(
    text: &str,
    from: &str,
    origin: &crate::ledger::task::TaskOrigin,
    driver: Option<&rumi_core::protocol::AgentDriverSpec>,
) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("自动转后台缺少任务内容".into());
    }
    let config_dir = crate::data_dir();
    if !action_surface(config_dir).allows(Action::Create) {
        return Err("permissions.task.allow 未开放 rumi_task/create".into());
    }
    let req = TaskToolRequest::Create {
        text: text.to_string(),
        runner: String::new(),
        priority: crate::ledger::task::AUTO_PRIORITY,
        resources: Vec::new(),
        depends_on: Vec::new(),
        from: from.trim().to_string(),
        dispatch: None,
        agent_driver: driver.cloned(),
        origin: origin.clone(),
        decision_scope: String::new(),
    };
    let data = config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::data_dir_or_default);
    let value = request_mutating_async(&data, req).await?;
    created_task_id(&value)
        .map(str::to_owned)
        .ok_or_else(|| "自动转后台未返回卡号".into())
}

/// 会话轮里发现要改的事已有在办卡：把这句话续到那张卡上，不新建第二张。
/// 成功返回卡号；失败返回原因，由调用方回落新建或原路。
pub(crate) async fn session_handoff_continue(
    task_id: &str,
    text: &str,
    from: &str,
) -> Result<String, String> {
    let task_id = task_id.trim();
    let text = text.trim();
    if task_id.is_empty() || text.is_empty() {
        return Err("续办在办卡缺少卡号或要求".into());
    }
    let config_dir = crate::data_dir();
    if !action_surface(config_dir).allows(Action::Continue) {
        return Err("permissions.task.allow 未开放 rumi_task/continue".into());
    }
    let req = TaskToolRequest::Continue {
        task_id: task_id.to_string(),
        text: text.to_string(),
        from: from.trim().to_string(),
    };
    let data = config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::data_dir_or_default);
    request_mutating_async(&data, req).await?;
    Ok(task_id.to_string())
}

async fn execute_async_with_origin(
    data: &Path,
    args: &Value,
    task_ctx: Option<&str>,
    origin: Option<&crate::ledger::task::TaskOrigin>,
) -> Result<Value, String> {
    match prepare_with_origin(data, args, task_ctx, origin)? {
        PreparedTask::Wait(id) => wait_task(data, &id, WAIT).await,
        PreparedTask::Notice(value) => Ok(value),
        PreparedTask::Mutate(req, reply) => {
            let mut value = request_mutating_async(data, req).await?;
            if origin.is_none() {
                if let Some(id) = reply.awaited_task_id(&value).map(str::to_owned) {
                    let observation = wait_task(data, &id, WAIT).await;
                    attach_observation(&mut value, &id, observation);
                }
            }
            // 会话轮（origin 有值）建卡即让位：不在轮内等结果，卡收尾由回程带回本会话。
            Ok(reply.finish(value))
        }
    }
}

enum PreparedTask {
    Wait(String),
    /// 入口提醒：未落卡，直接把提示回执交回模型（缺三要素 / 撞在途卡）。
    Notice(Value),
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

#[cfg(test)]
fn prepare(data: &Path, args: &Value, task_ctx: Option<&str>) -> Result<PreparedTask, String> {
    prepare_with_origin(data, args, task_ctx, None)
}

fn prepare_with_origin(
    data: &Path,
    args: &Value,
    task_ctx: Option<&str>,
    origin: Option<&crate::ledger::task::TaskOrigin>,
) -> Result<PreparedTask, String> {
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
    if args.await_result && (!matches!(action, Action::Create | Action::Promote) || args.handoff) {
        return Err("await_result 只能用于 create/promote，不能和 handoff 同用".into());
    }
    if matches!(action, Action::List | Action::Board | Action::Show) {
        return Ok(PreparedTask::Mutate(
            TaskToolRequest::Read { args: raw_args },
            TaskReply::Forward,
        ));
    }
    match action {
        Action::List | Action::Board | Action::Show => {
            unreachable!("read actions forwarded above")
        }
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
            if let Some(driver) = args.agent_driver.as_ref() {
                validate_agent_driver(driver)?;
            }
            let runner = resolve_assignee(&args)?;
            if !args.confirm {
                if let Some(receipt) = create_entry_reminder(data, &text, task_ctx, verb) {
                    return Ok(PreparedTask::Notice(receipt));
                }
            }
            let from = args.from.clone().unwrap_or_default();
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Create {
                    text,
                    runner,
                    priority: args.priority.unwrap_or(crate::ledger::task::AUTO_PRIORITY),
                    resources: args.resources.unwrap_or_default(),
                    depends_on: args.depends_on.unwrap_or_default(),
                    from,
                    dispatch,
                    agent_driver: args.agent_driver.clone(),
                    origin: origin.cloned().unwrap_or_default(),
                    decision_scope: args.decision_scope.clone().unwrap_or_default(),
                },
                TaskReply::Create {
                    await_result: args.await_result,
                },
            ))
        }
        Action::Continue => {
            let text = require_create_text(&args, "continue")?;
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Continue {
                    task_id,
                    text,
                    from,
                },
                TaskReply::Forward,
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
        Action::Defer => {
            let task_id = resolve_task_for_action(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            let deferred = match (args.clear_deferred, args.deferred.clone()) {
                (true, Some(_)) => {
                    return Err("defer 的 clear_deferred 不能和 deferred 同传".into());
                }
                (true, None) => None,
                (false, Some(input)) => {
                    crate::ledger::task::validate_deferred_input(&input)?;
                    Some(input)
                }
                (false, None) => {
                    return Err("defer 需要 deferred 对象，或传 clear_deferred=true".into());
                }
            };
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Defer {
                    task_id,
                    deferred,
                    from,
                },
                TaskReply::Forward,
            ))
        }
        Action::Link => {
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
    }
}

fn validate_agent_driver(driver: &rumi_core::protocol::AgentDriverSpec) -> Result<(), String> {
    let name = driver.name.trim();
    if !matches!(name, "dsh" | "copilot") {
        return Err(format!("agent_driver.name 不支持：{name}（当前支持 dsh、copilot）"));
    }
    if driver.cwd.chars().any(char::is_control) || driver.cwd.chars().count() > 4096 {
        return Err("agent_driver.cwd 非法或过长".into());
    }
    Ok(())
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

/// 建卡三要素：只做提醒，不是硬校验；语义相近的说法都收。
const CREATE_ELEMENTS: [(&str, &[&str]); 3] = [
    ("改什么", &["改什么", "做什么", "要做", "目标"]),
    ("交付物", &["交付物", "交付", "产出"]),
    ("怎么验收", &["怎么验收", "验收", "核对"]),
];

fn missing_create_elements(text: &str) -> Vec<&'static str> {
    CREATE_ELEMENTS
        .iter()
        .filter(|(_, words)| !words.iter().any(|word| text.contains(word)))
        .map(|(label, _)| *label)
        .collect()
}

/// 相似判断前去掉三要素标签与固定措辞：否则两张正常卡会因共用「改什么/交付物/怎么验收」而误判相似。
fn strip_create_labels(text: &str) -> String {
    let mut out = text.to_string();
    for token in [
        "怎么验收",
        "改什么",
        "做什么",
        "交付物",
        "核对参考（原验收项）",
        "验收",
        "交付",
        "目标",
        "产出",
        "要做",
    ] {
        out = out.replace(token, " ");
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 在途卡里标题或目标与本次目标高度相似的，按台账顺序最多列 5 张。
fn similar_open_tasks(data: &Path, text: &str, task_ctx: Option<&str>) -> Vec<Value> {
    let stripped = strip_create_labels(text);
    let first_line = strip_create_labels(text.lines().next().unwrap_or(text));
    let hits = |other: &str| -> bool {
        let other = strip_create_labels(other);
        let other = other.trim();
        !other.is_empty()
            && (crate::ledger::task::similar_request(&stripped, other)
                || (!first_line.is_empty()
                    && crate::ledger::task::similar_request(&first_line, other)))
    };
    crate::ledger::task::list_open(data)
        .into_iter()
        .filter(|record| task_ctx != Some(record.id.as_str()))
        .filter(|record| {
            hits(&record.title) || hits(&record.goal) || hits(&record.original_request)
        })
        .take(5)
        .map(|record| {
            let title = if record.title.trim().is_empty() {
                record
                    .goal
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(60)
                    .collect()
            } else {
                record.title.trim().to_string()
            };
            json!({
                "task_id": record.id,
                "title": title,
                "status": record.status.as_str(),
            })
        })
        .collect()
}

/// 建卡入口两道提醒：缺三要素、撞在途重复。命中任一又不带 confirm 时不落卡，回提示。
fn create_entry_reminder(
    data: &Path,
    text: &str,
    task_ctx: Option<&str>,
    verb: &str,
) -> Option<Value> {
    let missing = missing_create_elements(text);
    let similar = similar_open_tasks(data, text, task_ctx);
    if missing.is_empty() && similar.is_empty() {
        return None;
    }
    let mut reasons = Vec::new();
    if !missing.is_empty() {
        reasons.push(format!("目标正文缺「{}」", missing.join("、")));
    }
    if !similar.is_empty() {
        let ids: Vec<String> = similar
            .iter()
            .map(|task| {
                format!(
                    "{}（{}）",
                    task["task_id"].as_str().unwrap_or(""),
                    task["status"].as_str().unwrap_or("")
                )
            })
            .collect();
        reasons.push(format!("在途卡高度相似：{}", ids.join("、")));
    }
    let hint = crate::prompts::texts::texts()
        .create_reminder
        .replace("{verb}", verb)
        .replace("{reasons}", &reasons.join("；"));
    Some(json!({
        "phase": "needs_confirm",
        "created": false,
        "action": verb,
        "hint": hint,
        "missing": missing,
        "similar_tasks": similar,
        "confirm": "传 confirm=true 重调一次才落卡（例外路径，不硬拒）",
    }))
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

pub(crate) fn link_receipt(task_id: String, link: rumi_core::protocol::TaskExternalLink) -> Value {
    json!({
        "phase":"linked",
        "task_id": task_id,
        "kind": link.kind,
        "reference": link.r#ref,
        "open": link.open,
        "label": link.label,
    })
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

fn require_non_empty_update(args: &TaskArgs) -> Result<(), String> {
    if args.priority.is_none() && args.resources.is_none() && args.depends_on.is_none() {
        return Err(
            "update 至少需要 priority/resources/depends_on 之一（资源与依赖可用空数组清空）"
                .to_string(),
        );
    }
    Ok(())
}

async fn request_mutating_async(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    match resolve_mutating_route(data) {
        TaskRoute::InProcess => {
            let hub = configured_hub().ok_or("当前进程没有 Rumi 连接，rumi_task 不可用")?;
            request_inner(hub, req).await
        }
        TaskRoute::HubLocal { owner } => {
            let req = req.with_default_owner(owner);
            tokio::task::spawn_blocking(move || request_from_hub_dispatch(req))
                .await
                .map_err(|error| format!("rumi_task 执行任务失败：{error}"))?
        }
        TaskRoute::PreferredHub { data, owner } => {
            let req = req.with_default_owner(owner);
            request_from_data_async(&data, req).await
        }
    }
}

pub(super) async fn request_read_async(
    access: super::task_read::Access,
    args: Value,
) -> Result<Value, String> {
    let data = crate::data_dir_or_default();
    request_mutating_async(&data, TaskToolRequest::ReadAccess { access, args }).await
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
            | TaskToolRequest::Continue { from, .. }
            | TaskToolRequest::Reassign { from, .. }
            | TaskToolRequest::Update { from, .. }
            | TaskToolRequest::Defer { from, .. }
            | TaskToolRequest::Control { from, .. }
            | TaskToolRequest::Link { from, .. } => {
                if from.trim().is_empty() {
                    *from = owner;
                }
            }
            TaskToolRequest::Read { .. } | TaskToolRequest::ReadAccess { .. } => {}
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

macro_rules! send_then_wait {
    ($client:expr, $msg:expr, $task_id:expr, $phase:expr, $label:expr) => {{
        $client
            .send($msg)
            .await
            .map_err(|error| format!("{}：{error}", $label))?;
        wait_simple_sys($client, &$task_id, $phase).await
    }};
}

async fn send_request(client: &mut Client, req: TaskToolRequest) -> Result<Value, String> {
    match req {
        TaskToolRequest::Create {
            text,
            runner,
            priority,
            resources,
            depends_on,
            dispatch,
            agent_driver,
            origin,
            decision_scope,
            ..
        } => {
            client
                .send(ClientMsg::TaskCreate {
                    text,
                    runner,
                    priority,
                    resources,
                    depends_on,
                    dispatch,
                    agent_driver,
                    session: origin.session,
                    anchor_job: origin.anchor_job,
                    decision_scope,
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
        TaskToolRequest::Continue {
            task_id,
            text,
            from,
        } => {
            let id = task_id.clone();
            send_then_wait!(
                client,
                ClientMsg::TaskEvent {
                    job_id: id,
                    action: crate::task_ops::CONTINUE_ACTION.into(),
                    target: from,
                    result: text,
                },
                task_id,
                "continue",
                "追问写出失败"
            )
        }
        TaskToolRequest::Reassign {
            task_id,
            runner,
            note,
            from,
        } => {
            let id = task_id.clone();
            send_then_wait!(client, ClientMsg::TaskReassign { id, runner, note, from: Some(from) }, task_id, "reassign", "改派写出失败")
        }
        TaskToolRequest::Update {
            task_id,
            priority,
            resources,
            depends_on,
            from,
        } => {
            let id = task_id.clone();
            send_then_wait!(client, ClientMsg::TaskUpdate { id, priority, resources, depends_on, from: Some(from) }, task_id, "update", "更新调度写出失败")
        }
        TaskToolRequest::Defer {
            task_id,
            deferred,
            from,
        } => {
            let id = task_id.clone();
            let deferred = match deferred {
                Some(value) => Some(
                    serde_json::to_value(value)
                        .map_err(|error| format!("复查信息序列化失败：{error}"))?,
                ),
                None => None,
            };
            let clear = deferred.is_none();
            send_then_wait!(
                client,
                ClientMsg::TaskDefer {
                    id,
                    deferred,
                    clear,
                    from: Some(from)
                },
                task_id,
                "defer",
                "复查信息写出失败"
            )
        }
        TaskToolRequest::Control {
            task_id,
            action,
            text,
            from,
        } => {
            let id = task_id.clone();
            send_then_wait!(client, ClientMsg::TaskControl { id, action, text, from: Some(from) }, task_id, "control", "控制写出失败")
        }
        TaskToolRequest::Link {
            task_id,
            kind,
            reference,
            open,
            label,
            from,
        } => {
            let id = task_id.clone();
            send_then_wait!(client, ClientMsg::TaskLink { id, kind, reference, open, label, from: Some(from) }, task_id, "linked", "挂链接写出失败")
        }
        TaskToolRequest::ReadAccess { access, args } => {
            let id = rumi_core::protocol::nid();
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            client
                .send(ClientMsg::TaskRead {
                    id: id.clone(),
                    action,
                    args,
                    asker: access.asker().to_string(),
                    room: access.room(),
                })
                .await
                .map_err(|error| format!("任务读请求写出失败：{error}"))?;
            read_reply(client, &id, |msg| match msg {
                ServerMsg::TaskReadResult { id: rid, result, error } if *rid == id => {
                    Some((error.clone(), result.clone()))
                }
                _ => None,
            })
            .await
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
            read_reply(client, &id, |msg| match msg {
                ServerMsg::TaskToolReadResult { id: rid, result, error } if *rid == id => {
                    Some((error.clone(), result.clone()))
                }
                _ => None,
            })
            .await
        }
    }
}

async fn read_reply<F>(client: &mut Client, id: &str, match_msg: F) -> Result<Value, String>
where
    F: Fn(&ServerMsg) -> Option<(Option<String>, Option<Value>)>,
{
    loop {
        match client.recv().await {
            Some(Ok(msg)) => {
                if let Some((error, result)) = match_msg(&msg) {
                    return match error {
                        Some(message) => Err(message),
                        None => Ok(result.unwrap_or_else(|| json!({}))),
                    };
                }
                if let ServerMsg::Err { message } = msg {
                    return Err(message);
                }
            }
            Some(Err(error)) => return Err(format!("任务读回执读取失败：{error}")),
            None => return Err(format!("Hub 已断开，未取得任务读回执：{id}")),
        }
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
    fn continue_prepare_trims_text_and_defaults_from_to_proposer() {
        let data = temp_data("continue-prepare");
        written_task(&data, "cont-1", "smc", "workerone");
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
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn continue_requires_task_id_and_nonempty_text() {
        let data = temp_data("continue-validation");
        written_task(&data, "cont-1", "smc", "workerone");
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
            .contains("continue: task_id+要补的要求"));
        // 名单只开 show 时拒；开了 rumi_task/continue 就放行到任务解析。
        let data = with_allow("continue-gated", r#"["rumi_task/show"]"#);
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
        written_task(&data, "cont-gate", "smc", "workerone");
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

    fn with_allow(tag: &str, allow: &str) -> PathBuf {
        let data = temp_data(tag);
        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            format!(r#"{{"permissions":{{"task":{{"allow":{allow}}}}}}}"#),
        )
        .unwrap();
        data
    }

    fn written_task(data: &Path, id: &str, from: &str, runner: &str) {
        let rec = crate::ledger::task::TaskRecord {
            id: id.into(),
            source: crate::ledger::task::TaskSource { from: from.into(), ..Default::default() },
            runner: runner.into(),
            ..Default::default()
        };
        crate::ledger::task::save(data, &rec).expect("写任务记录");
    }

    #[test]
    fn task_allow_surfaces_open_catalog_or_reject_gated_actions() {
        let surface = action_surface(None);
        let all: Vec<&str> = ACTION_CATALOG.iter().map(|spec| spec.name).collect();
        assert_eq!(surface.names(), all);
        assert_eq!(default_advertised_names(), surface.names());
        assert!(ACTION_CATALOG.iter().all(|spec| surface.allows(spec.action)), "all catalog actions advertised");
        assert_eq!(Action::parse(" Cancel ").unwrap(), Action::Cancel);
        assert!(Action::parse("nope").unwrap_err().contains("action enum"));
        for (tag, allow) in [("surface-all", r#"["*"]"#), ("surface-all", r#"["rumi_task"]"#),
            ("surface-all", r#"["rumi_task/*"]"#), ("surface-broken", r#""not-an-array""#)] {
            let data = with_allow(tag, allow);
            let s = action_surface(Some(&data));
            if allow.contains("not-an-array") {
                assert!(s.names().is_empty() && !s.allows(Action::Cancel));
            } else {
                assert_eq!(s.names().len(), ACTION_CATALOG.len(), "{allow}");
                assert!(s.advertises(Action::Stop) && s.allows(Action::Delete), "{allow}");
            }
            let _ = std::fs::remove_dir_all(&data);
        }
        let data = with_allow("surface-open-cancel", r#"["rumi_task/show","rumi_task/cancel"]"#);
        let schema = Task::parameters_for(Some(&data));
        assert!(schema["properties"]["action"]["enum"].as_array().unwrap().iter().any(|v| v == "cancel"));
        let surface = action_surface(Some(&data));
        assert!(surface.allows(Action::Cancel) && !surface.allows(Action::Delete));
        let error = prepare(&data, &json!({"action":"cancel","task_id":"no-such-card","from":"tester"}), None).err().unwrap();
        assert!(!error.contains("permissions.task.allow"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
        let data = with_allow("surface-only-show", r#"["rumi_task/show"]"#);
        assert_eq!(Task::parameters_for(Some(&data))["properties"]["action"]["enum"], json!(["show"]));
        let error = prepare(&data, &json!({"action":"create","text":"x"}), None).err().unwrap();
        assert!(error.contains("permissions.task.allow") && error.contains("当前允许：show"), "{error}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn promote_shares_the_create_channel_and_is_gated() {
        let data = temp_data("promote-create-channel");
        let plan = "计划一条：核对只读取证链路并落报告";
        let make = |action: &str, await_result: bool| prepare(&data, &json!({
            "action": action, "text": plan, "assignee": "workerone", "confirm": true,
            "depends_on": ["1a2843f5443-1de"], "await_result": await_result,
        }), None).unwrap();
        let PreparedTask::Mutate(req, reply) = make("promote", false) else { panic!("promote 应走建卡通道") };
        assert!(matches!(reply, TaskReply::Create { await_result: false }));
        let PreparedTask::Mutate(create_req, _) = make("create", false) else { panic!("create 应走建卡通道") };
        let fields = |r: TaskToolRequest| match r {
            TaskToolRequest::Create { text, runner, priority, resources, depends_on, from, dispatch, .. } =>
                (text, runner, priority, resources, depends_on, from, dispatch),
            _ => panic!("应复用 Create 请求"),
        };
        let promote_fields = fields(req);
        assert_eq!(promote_fields, fields(create_req));
        assert_eq!((promote_fields.0.as_str(), promote_fields.1.as_str()), (plan, "workerone"));
        let PreparedTask::Mutate(_, reply) = make("promote", true) else { panic!("promote 应走建卡通道") };
        assert!(matches!(reply, TaskReply::Create { await_result: true }));
        let error = prepare(&data, &json!({"action":"promote","assignee":"workerone"}), None).err().unwrap();
        assert!(error.contains("promote 需要非空 text"), "{error}");
        assert!(matches!(prepare(&data, &json!({"action":"promote","text":"x","confirm":true}), None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _)) if runner.is_empty()));
        let error = prepare(&data, &json!({"action":"promote","text":"x","assignee":"workerone","await_result":true,"handoff":true}), None).err().unwrap();
        assert!(error.contains("await_result"), "{error}");
        let schema = Task::parameters_for(None);
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|value| value == "promote"));
        assert!(schema["properties"]["action"]["description"].as_str().unwrap().contains("promote: text[/assignee]（会话内一条计划升成卡）"));
        let gated = with_allow("promote-gated", r#"["rumi_task/create"]"#);
        let error = prepare(&gated, &json!({"action":"promote","text":"x","assignee":"workerone"}), None).err().unwrap();
        assert!(error.contains("permissions.task.allow"), "{error}");
        for dir in [data, gated] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[test]
    fn task_link_receipt_matches_the_saved_link() {
        let data = temp_data("link-receipt");
        crate::ledger::task::save(&data, &crate::ledger::task::TaskRecord { id: "link-card".into(), ..Default::default() }).unwrap();
        let mut args = json!({
            "action": "link", "task_id": "link-card", "kind": " NOTE ",
            "reference": " plan.md ", "open": " https://example.test/plan?token=placeholder ", "label": " Plan ",
        });
        let link_args = |args: &Value| {
            crate::task_ops::link_task(
                &data, args["task_id"].as_str().unwrap(), args["kind"].as_str().unwrap(),
                args["reference"].as_str().unwrap(), args["open"].as_str().map(str::to_string),
                args["label"].as_str().map(str::to_string),
            )
            .map(|(task_id, link)| link_receipt(task_id, link))
        };
        let receipt = link_args(&args).unwrap();
        assert_eq!(link_args(&args).unwrap(), receipt);
        args["open"] = json!("  ");
        assert!(link_args(&args).is_err());
        let record = crate::ledger::task::load(&data, "link-card").unwrap();
        let [link] = record.external_links.as_slice() else { panic!("expected exactly one saved link") };
        assert_eq!(link.open, "https://example.test/plan");
        assert_eq!(receipt, json!({
            "phase": "linked", "task_id": record.id, "kind": link.kind,
            "reference": link.r#ref, "open": link.open, "label": link.label,
        }));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn create_prepare_keeps_hub_ownership_and_rejects_retired_fields() {
        // 创建/推广是否让位由成功回执决定；参数中的 handoff/await_result 已不参与。
        let data = temp_data("create-prepare");
        for args in [
            json!({"action": "create", "await_result": true, "handoff": true}),
            json!({"action": "show", "await_result": true}),
        ] {
            let Err(error) = prepare(&data, &args, None) else { panic!("invalid await_result reached dispatch") };
            assert!(error.contains("await_result"));
        }
        let PreparedTask::Mutate(req, _) =
            prepare(&data, &json!({"action":"create","text":"只跑个命令","assignee":"workerone","confirm":true}), None).unwrap()
        else { panic!("create 应进入派单请求") };
        assert!(matches!(req, TaskToolRequest::Create { dispatch: None, .. }));
        assert!(crate::ledger::task::list(&data).is_empty(), "prepare 只做参数校验，落卡由 Hub 负责");
        assert!(matches!(prepare(&data, &json!({"action":"create","text":"生成清单","confirm":true}), None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _)) if runner.is_empty()));
        assert!(matches!(prepare(&data, &json!({"action":"create","text":"生成清单","assignee":"workerone","confirm":true}), None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _)) if runner == "workerone"));
        let mut create = json!({
            "action": "create", "text": "整理文件", "assignee": "workerone", "confirm": true,
            "dispatch": {
                "input": {"reference": "fixtures/orders.csv", "version": "v2"},
                "output": {"reference": "reports/orders.csv", "subject": "首行"}
            }
        });
        assert!(matches!(prepare(&data, &create, None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { dispatch: Some(spec), .. }, _)) if spec.executor.is_none()));
        create["dispatch"]["output"]["store_session"] = json!({});
        assert!(execute_async_with_origin(&data, &create, None, None).await.unwrap_err().contains("unknown field `store_session`"));
        let duplicate = json!({"phase": "duplicate", "task_id": "matching-card",
            "duplicate_of": "matching-card", "duplicate_hint": "先 show 该卡判断续跑"});
        let created = json!({"phase":"created","task_id":"new-card"});
        let make = || match prepare(&data, &json!({"action":"create","text":"[用户] 整理文件","assignee":"workerone","confirm":true}), None).unwrap() {
            PreparedTask::Mutate(_, reply) => reply,
            _ => panic!("create must go to the Hub"),
        };
        assert_eq!(make().finish(duplicate.clone()), duplicate);
        assert_eq!(make().finish(created.clone()), created);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn create_entry_prints_reminder_and_normal_receipts() {
        use crate::ledger::task::{save, TaskRecord, TaskSource, TaskStatus};
        let data = temp_data("create-entry-reminders");
        let complete = "改什么：给报表加导出按钮\n交付物：导出入口与提交\n怎么验收：实机点一次导出成功";

        // 路径一：缺三要素（不传新参数的旧调用）→ 回提示、不落卡。
        let missing = json!({"action": "create", "text": "只跑个命令", "assignee": "workerone"});
        let receipt = match prepare(&data, &missing, None).unwrap() {
            PreparedTask::Notice(value) => value,
            _ => panic!("缺三要素应先回提示、不落卡"),
        };
        println!("[路径一 缺三要素] {}", serde_json::to_string(&receipt).unwrap());
        assert_eq!(receipt["phase"], "needs_confirm");
        assert_eq!(receipt["created"], json!(false));
        assert_eq!(receipt["missing"], json!(["改什么", "交付物", "怎么验收"]));
        assert!(crate::ledger::task::list(&data).is_empty());

        // 路径二：在途卡标题/目标高度相似 → 列出这些卡并提示续卡。
        let dup_id = "1a29existdup-001";
        save(&data, &TaskRecord {
            id: dup_id.into(),
            source: TaskSource { from: "mac".into(), ..Default::default() },
            runner: "workerone".into(),
            title: "给报表加导出按钮".into(),
            goal: complete.into(),
            status: TaskStatus::Doing,
            ..Default::default()
        }).expect("写重复在途卡");
        let duplicate = json!({"action": "create", "text": complete, "assignee": "workerone"});
        let receipt = match prepare(&data, &duplicate, None).unwrap() {
            PreparedTask::Notice(value) => value,
            _ => panic!("撞在途卡应先回提示、不落卡"),
        };
        println!("[路径二 重复在途] {}", serde_json::to_string(&receipt).unwrap());
        assert_eq!(receipt["phase"], "needs_confirm");
        assert_eq!(receipt["missing"], json!([]));
        assert!(receipt["similar_tasks"].as_array().unwrap().iter().any(|task|
            task["task_id"] == dup_id && task["status"] == "doing"));

        // 显式确认参数（例外路径）不硬拒：带 confirm=true 同参数直接走建卡通道。
        let confirmed = json!({"action": "create", "text": "只跑个命令",
            "assignee": "workerone", "confirm": true});
        assert!(matches!(prepare(&data, &confirmed, None).unwrap(),
            PreparedTask::Mutate(TaskToolRequest::Create { .. }, _)));

        // 路径三：正常建卡——不传 confirm 的旧调用直接走 Hub 建卡，回执仍是 created。
        let normal_text = "改什么：修复 cron 定时任务漏触发\n交付物：调度修复与提交\n怎么验收：到点触发一次并核对日志";
        let normal = json!({"action": "create", "text": normal_text, "assignee": "workerone"});
        struct ResetHubDispatch;
        impl Drop for ResetHubDispatch {
            fn drop(&mut self) { clear_hub_dispatch(); }
        }
        let _reset_dispatch = ResetHubDispatch;
        let sent = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&sent);
        let _dispatch = hub_dispatch_test_lock().lock().await;
        install_hub_dispatch(Arc::new(move |request| {
            *counter.lock().unwrap() += 1;
            match request {
                TaskToolRequest::Create { text, .. } => Ok(json!({
                    "phase": "created",
                    "task_id": "1a29normal-001",
                    "runner": "workerone",
                    "status": "todo",
                    "title": text.lines().next().unwrap_or(""),
                })),
                _ => Err("意外请求".into()),
            }
        }));
        let reminder = execute_async_with_origin(&data, &missing, None, None).await.unwrap();
        let receipt = execute_async_with_origin(&data, &normal, None, None).await.unwrap();
        let sent_count = *sent.lock().unwrap();
        clear_hub_dispatch();
        println!("[路径三 正常建卡] {}", serde_json::to_string(&receipt).unwrap());
        assert_eq!(reminder["phase"], "needs_confirm");
        assert_eq!(sent_count, 1, "提示路径不落卡，正常建卡只发一次 Hub 请求");
        assert_eq!(receipt["phase"], "created");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_timeout_does_not_mutate_card_and_late_delivery_is_observable() {
        use crate::ledger::task::{load, on_job, save, JobEvent, TaskRecord, TaskStatus};
        let data = temp_data("wait-timeout");
        let id = "1a25watch-1";
        save(&data, &TaskRecord { id: id.into(), status: TaskStatus::Doing, ..Default::default() }).unwrap();
        let card = load(&data, id).unwrap();
        let receipt = wait_task(&data, id, Duration::ZERO).await.unwrap();
        assert_eq!((&receipt["status"], &receipt["task_id"]), (&json!("unknown"), &json!(id)));
        assert_eq!(load(&data, id).unwrap(), card);
        assert!(execute_async_with_origin(&data, &json!({"action": "wait", "task_id": id}), Some(id), None)
            .await.unwrap_err().contains("不能等待自己"));
        on_job(&data, &JobEvent { id, phase: "done", kind: "managed_task", result: "已回报\nRUMI_SELFCHECK {\"tests_passed\":1,\"commit\":\"abc1234\",\"command\":\"cargo test --locked --lib\"}", ..Default::default() }).unwrap();
        // 执行 done 不直接结案：卡停 doing 等收尾判断，wait 继续等而不提前交回执。
        let receipt = wait_task(&data, id, Duration::ZERO).await.unwrap();
        assert_eq!((&receipt["status"], &receipt["last_observed_status"]), (&json!("unknown"), &json!("doing")));
        let mut card = load(&data, id).unwrap();
        assert!(crate::ledger::task::finalize_ready(&card));
        crate::ledger::task::settle_done(&mut card, "收尾：已完成。");
        save(&data, &card).unwrap();
        let receipt = execute_async_with_origin(&data, &json!({"action": "wait", "task_id": id}), None, None).await.unwrap();
        assert_eq!(receipt["status"], "done");
        assert!(receipt["result"].as_str().unwrap().contains("已回报"));
        assert_eq!(receipt["delivery_state"]["execution_delivered"], id);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_wakes_observers_and_sees_external_replacements() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};
        let data = temp_data("wait-local-wakeup");
        let record = TaskRecord {
            id: "await-local".into(), status: TaskStatus::Doing,
            dispatch_id: "dispatch".into(), ..Default::default()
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
            .await.expect("local save should wake both observers before polling");
        for reply in [first.unwrap(), second.unwrap()] {
            assert_eq!((&reply["status"], &reply["result"]), (&json!("done"), &json!(settled.result)));
        }

        let record = TaskRecord {
            id: "await-external".into(), status: TaskStatus::Doing,
            dispatch_id: "dispatch".into(), ..Default::default()
        };
        save(&data, &record).unwrap();
        let mut wait = std::pin::pin!(wait_task_with_poll(
            &data, &record.id, Duration::from_secs(10), Duration::from_millis(10),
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
            .await.expect("external replacement should still be observed by polling").unwrap();
        assert_eq!((&reply["status"], &reply["result"]), (&json!("done"), &json!(settled.result)));
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// 前置未 done 时本卡停在 todo 等待：依赖注记不是交付，wait 不得提前收口。
    #[tokio::test]
    async fn wait_keeps_waiting_while_a_dependency_is_pending() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};
        let data = temp_data("wait-dependency");
        let prerequisite = TaskRecord { id: "await-prerequisite".into(), status: TaskStatus::Doing, ..Default::default() };
        let record = TaskRecord {
            id: "await-dependent".into(), status: TaskStatus::Todo, dispatch_id: "dispatch".into(),
            depends_on: vec![prerequisite.id.clone()], ..Default::default()
        };
        save(&data, &prerequisite).unwrap();
        save(&data, &record).unwrap();
        let reply = wait_task_with_poll(&data, &record.id, Duration::from_millis(50), Duration::from_millis(10))
            .await.unwrap();
        assert_eq!((&reply["phase"], &reply["last_observed_status"]), (&json!("wait_timeout"), &json!("todo")));
        assert!(crate::ledger::task::load(&data, &record.id).unwrap().result.is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn create_observation_preserves_creation_evidence_on_timeout_or_wait_error() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};
        let data = temp_data("create-await-receipt");
        let id = "await-card";
        let created = json!({"phase": "created", "task_id": id, "dispatch_id": "initial", "status": "todo"});
        let reply = TaskReply::Create { await_result: true };
        assert_eq!(reply.awaited_task_id(&created), Some(id));
        assert!(reply.awaited_task_id(&json!({"phase": "reused", "task_id": id})).is_none());
        let mut missing = created.clone();
        attach_observation(&mut missing, id, wait_task(&data, id, Duration::ZERO).await);
        assert_eq!(missing["observation"]["phase"], "wait_error");
        assert_eq!(created_id(&missing.to_string()).as_deref(), Some(id));
        save(&data, &TaskRecord { id: id.into(), status: TaskStatus::Doing, ..Default::default() }).unwrap();
        let mut timed_out = created;
        attach_observation(&mut timed_out, id, wait_task(&data, id, Duration::ZERO).await);
        assert_eq!(timed_out["observation"]["phase"], "wait_timeout");
        assert_eq!(created_id(&timed_out.to_string()).as_deref(), Some(id));
        assert_eq!(crate::ledger::task::load(&data, id).unwrap().status, TaskStatus::Doing);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_returns_a_bounded_current_delivery_preview() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};
        let data = temp_data("wait-delivery-preview");
        let record = TaskRecord {
            id: "wait-card".into(), status: TaskStatus::Todo,
            result: "已停止，回执可回读".into(), dispatch_id: "current".into(),
            delivery_job: "runner-job".into(),
            delivery_result: format!("report.csv\n{}\n完成", "交付内容".repeat(512)),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let reply = wait_task(&data, &record.id, Duration::ZERO).await.unwrap();
        assert_eq!((&reply["status"], &reply["result"]), (&json!("todo"), &json!(record.result)));
        let delivery = reply["delivery_result"].as_str().unwrap();
        assert!(delivery.starts_with("report.csv") && delivery.ends_with("完成"));
        assert!(delivery.len() < record.delivery_result.len());
        assert_eq!(reply["truncated_fields"], json!(["delivery_result"]));
        assert_eq!(reply["delivery_state"]["execution_delivered"], "runner-job");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn control_from_prefers_ctx_and_unwraps_device_target() {
        let data = temp_data("control-from");
        written_task(&data, "t1", "smc", "workerone");
        written_task(&data, "ctx1", "smc", "rumi");
        assert_eq!(resolve_control_from(&data, "t1", None, Some("ctx1")).unwrap(), "rumi");
        written_task(&data, "ctx2", "smc", "smc/MBP/rumi");
        assert_eq!(resolve_control_from(&data, "t1", None, Some("ctx2")).unwrap(), "rumi");
        assert_eq!(resolve_control_from(&data, "t1", Some("operator".into()), Some("ctx1")).unwrap(), "operator");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn task_route_resolves_in_process_hub_or_preferred_fallback() {
        let data = Path::new("/tmp/ignored");
        let fallback = || PathBuf::from("/tmp/fallback");
        assert_eq!(resolve_task_route(true, true, Some(data), None, fallback), TaskRoute::InProcess);
        assert_eq!(resolve_task_route(false, true, Some(data), Some("mac".into()), fallback),
            TaskRoute::HubLocal { owner: "mac".into() });
        assert_eq!(resolve_task_route(false, true, Some(data), None, fallback),
            TaskRoute::HubLocal { owner: rumi_core::protocol::DEFAULT_SOURCE.to_string() });
        assert_eq!(resolve_task_route(false, false, Some(Path::new("/tmp/process-data")), Some("mac".into()),
            || panic!("fallback should not run when process data exists")),
            TaskRoute::PreferredHub { data: PathBuf::from("/tmp/process-data"), owner: "mac".into() });
        assert_eq!(resolve_task_route(false, false, None, Some("mac".into()), || PathBuf::from("/tmp/fallback-data")),
            TaskRoute::PreferredHub { data: PathBuf::from("/tmp/fallback-data"), owner: "mac".into() });
    }

    #[test]
    fn update_args_cannot_write_done() {
        let data = temp_data("update-status-done");
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord { id: "order-card".into(), ..Default::default() },
        )
        .unwrap();

        // status 是 list 只读筛选，不是 update 的写字段；只给 status 直接拒绝。
        let error = prepare(
            &data,
            &json!({"action": "update", "task_id": "order-card", "status": "done"}),
            None,
        )
        .err().unwrap();
        assert!(error.contains("update 至少需要 priority/resources/depends_on"), "{error}");

        // 即使带上合法 update 字段，status 也不进入请求通道，无从把卡写成 done。
        let prepared = prepare(
            &data,
            &json!({"action": "update", "task_id": "order-card", "priority": 5, "status": "done", "from": "tester"}),
            None,
        )
        .unwrap();
        match prepared {
            PreparedTask::Mutate(req, _) => match req {
                TaskToolRequest::Update { priority, .. } => assert_eq!(priority, Some(5)),
                _ => panic!("update 应走 Update 请求"),
            },
            _ => panic!("update 应走 Mutate 通道"),
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn defer_prepare_validates_the_generic_protocol_and_clear_switch() {
        let data = temp_data("defer-prepare");
        crate::ledger::task::save(
            &data,
            &crate::ledger::task::TaskRecord {
                id: "async-card".into(),
                status: crate::ledger::task::TaskStatus::Doing,
                source: crate::ledger::task::TaskSource {
                    from: "tester".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let (_, schema) = Task::schema_for(Some(&data));
        assert!(schema["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "defer"));
        assert!(schema["properties"]["deferred"]["properties"]["check_tool"].is_object());
        assert!(schema["properties"]["clear_deferred"].is_object());

        let input = json!({
            "work_id":"work-1",
            "check_tool":"mcp_demo_get",
            "check_args":{"id":"1"},
            "done_when":"状态变为 done",
            "result_hint":"取结果与产物",
            "interval_sec":30,
            "deadline_sec":600,
            "max_checks":5,
            "on_blocked":"需要授权时回来问"
        });
        let prepared = prepare(
            &data,
            &json!({"action":"defer","task_id":"async-card","deferred":input}),
            None,
        )
        .unwrap();
        match prepared {
            PreparedTask::Mutate(TaskToolRequest::Defer { task_id, deferred: Some(d), from }, _) => {
                assert_eq!(task_id, "async-card");
                assert_eq!(from, "tester");
                assert_eq!(d.work_id, "work-1");
                assert_eq!(d.check_tool, "mcp_demo_get");
                assert_eq!(d.interval_sec, 30);
            }
            _ => panic!("defer 应进入 Defer 请求"),
        }
        let cleared = prepare(
            &data,
            &json!({"action":"defer","task_id":"async-card","clear_deferred":true}),
            None,
        )
        .unwrap();
        assert!(matches!(cleared, PreparedTask::Mutate(TaskToolRequest::Defer { deferred: None, .. }, _)));
        for args in [
            json!({"action":"defer","task_id":"async-card"}),
            json!({"action":"defer","task_id":"async-card","clear_deferred":true,"deferred":input}),
            json!({"action":"defer","task_id":"async-card","deferred":{
                "work_id":"work-1","check_tool":"rm -rf","check_args":{},"done_when":"x","interval_sec":30
            }}),
            json!({"action":"defer","task_id":"async-card","deferred":{
                "work_id":"work-1","check_tool":"mcp_demo_get","check_args":{},"done_when":"x","interval_sec":30
            }}),
        ] {
            assert!(prepare(&data, &args, None).is_err(), "{args}");
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn create_accepts_only_supported_agent_driver_shape() {
        let data = temp_data("agent-driver-create");
        let schema = Task::schema_for(Some(&data)).1;
        let driver = &schema["properties"]["agent_driver"];
        assert_eq!(driver["properties"]["name"]["enum"], json!(["dsh", "copilot"]));
        assert_eq!(driver["required"], json!(["name"]));
        assert_eq!(driver["additionalProperties"], json!(false));

        let prepared = prepare(
            &data,
            &json!({
                "action":"create",
                "text":"改 Rumi 架构：交付 patch，按测试验收",
                "agent_driver":{"name":"dsh","cwd":"/tmp/rumi-worktree"},
                "confirm":true,
                "from":"tester"
            }),
            None,
        )
        .unwrap();
        match prepared {
            PreparedTask::Mutate(TaskToolRequest::Create { agent_driver: Some(driver), .. }, _) => {
                assert_eq!(driver.name, "dsh");
                assert_eq!(driver.cwd, "/tmp/rumi-worktree");
            }
            _ => panic!("create 应保留 agent_driver"),
        }
        for args in [
            json!({"action":"create","text":"x","agent_driver":{"name":"unknown-agent"}}),
            json!({"action":"create","text":"x","agent_driver":{"name":"dsh","unknown":1}}),
            json!({"action":"create","text":"x","agent_driver":{"cwd":"/tmp"}}),
        ] {
            match args {
                ref value if value["action"] == "create" => assert!(
                    !matches!(value["agent_driver"]["name"].as_str(), Some("dsh" | "copilot"))
                        || serde_json::from_value::<TaskArgs>(value.clone()).is_err()
                ),
                _ => unreachable!(),
            }
            assert!(serde_json::from_value::<TaskArgs>(args.clone()).is_err() || prepare(&data, &args, None).is_err(), "{args}");
        }
        assert!(prepare(
            &data,
            &json!({"action":"update","task_id":"missing","agent_driver":{"name":"dsh"}}),
            None,
        ).is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
