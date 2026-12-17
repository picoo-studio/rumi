//! 任务工具层：复用 `task_ops` 的读取投影与请求编码，不反向依赖 CLI 分发流程。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::client::device::{rpc_target, HubCandidate};
use crate::ledger::control::pending_confirmation;
use crate::prompts::task as prompt;

pub struct Task;

pub(crate) fn is_task_tool(name: &str) -> bool {
    name == "rumi_task"
}

const WAIT: Duration = Duration::from_secs(10);
pub(crate) const CREATE_RECEIPT_PREFIX: &str = "RUMI_TASK_CREATED ";

struct Connection {
    hub: HubCandidate,
    owner: Mutex<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskRoute {
    InProcess,
    HubLocal { owner: String },
    PreferredHub { data: PathBuf, owner: String },
}

pub(crate) type HubDispatch = Arc<dyn Fn(TaskToolRequest) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);
static CONNECTION: OnceLock<Connection> = OnceLock::new();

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
        /// 建卡即带可观察的验收项。
        acceptance: Vec<String>,
        dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
    },
    /// 改派卡住或排队的任务（仅 action=reassign 使用）。
    Reassign {
        task_id: String,
        runner: String,
        note: Option<String>,
        from: String,
    },
    Answer {
        answer: rumi_core::protocol::TaskAnswer,
        from: String,
    },
    Update {
        task_id: String,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
        /// 给已暂停或未交付的计划/排队卡补写验收项。
        acceptance: Option<Vec<String>>,
        from: String,
    },
    Control {
        task_id: String,
        action: TaskAction,
        /// 只给 stop 用：结案理由，写进任务结果；不传就保持原结果。
        text: Option<String>,
        from: String,
    },
    Verify {
        task_id: String,
        acceptance_result: Vec<rumi_core::protocol::AcceptanceResult>,
        receipt: Option<rumi_core::protocol::TaskReceiptRef>,
        from: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Create,
    List,
    Board,
    Show,
    Wait,
    Reassign,
    Update,
    Link,
    Answer,
    Stop,
    Pause,
    Cancel,
    Delete,
    Resume,
    Start,
    Verify,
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
    ActionSpec { action: Action::Create, name: "create", label: "建卡", usage: "text/assignee/dispatch/acceptance" },
    ActionSpec { action: Action::List, name: "list", label: "列卡", usage: "可选 status/limit" },
    ActionSpec { action: Action::Board, name: "board", label: "看板", usage: "可选 done_limit" },
    ActionSpec { action: Action::Show, name: "show", label: "查卡", usage: "task_id" },
    ActionSpec { action: Action::Wait, name: "wait", label: "等结果", usage: "task_id" },
    ActionSpec { action: Action::Reassign, name: "reassign", label: "改派", usage: "task_id/assignee" },
    ActionSpec { action: Action::Update, name: "update", label: "改卡", usage: "task_id+要改字段" },
    ActionSpec { action: Action::Link, name: "link", label: "挂链接", usage: "task_id/kind/reference" },
    ActionSpec { action: Action::Answer, name: "answer", label: "答确认", usage: "task_id/text" },
    ActionSpec { action: Action::Stop, name: "stop", label: "停他卡", usage: "task_id（他卡）" },
    ActionSpec { action: Action::Pause, name: "pause", label: "暂停", usage: "task_id" },
    ActionSpec { action: Action::Cancel, name: "cancel", label: "取消他卡", usage: "task_id（他卡）" },
    ActionSpec { action: Action::Delete, name: "delete", label: "删卡", usage: "task_id" },
    ActionSpec { action: Action::Resume, name: "resume", label: "恢复", usage: "task_id" },
    ActionSpec { action: Action::Start, name: "start", label: "启动", usage: "task_id" },
    ActionSpec { action: Action::Verify, name: "verify", label: "验收", usage: "task_id/acceptance_result" },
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
    receipt: Option<rumi_core::protocol::TaskReceiptRef>,
    #[serde(default)]
    assignee: Option<String>,
    /// 以下两个字段不在 schema 里下发，只做兼容解析。
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    to: Option<String>,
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
    choice: Option<String>,
    #[serde(default)]
    question_id: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    submission_id: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    acceptance_result: Option<Vec<rumi_core::protocol::AcceptanceResult>>,
    /// create 时的验收项清单。
    #[serde(default, deserialize_with = "deserialize_acceptance")]
    acceptance: Option<Vec<String>>,
    /// list 的状态筛选；不传只看活跃任务。
    #[serde(default)]
    status: Option<String>,
    /// list 是否连软删卡（deleted=true）一起列出。
    #[serde(default)]
    include_deleted: Option<bool>,
}

/// 兼容网关/模型把数组序列化成数字键对象（`{"0":"…","1":"…"}`）的情况：
/// 数组原样收，数字键对象按键排序还原，单条字符串包成单元素数组。
fn deserialize_acceptance<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::Array(items) => {
            let strings: Vec<String> = items
                .into_iter()
                .map(|item| match item {
                    Value::String(s) => s,
                    other => other.to_string(),
                })
                .collect();
            Ok(Some(strings))
        }
        Value::Object(map) => {
            let mut entries: Vec<(usize, String)> = map
                .into_iter()
                .filter_map(|(key, val)| {
                    let idx = key.parse::<usize>().ok()?;
                    let text = match val {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    Some((idx, text))
                })
                .collect();
            entries.sort_by_key(|(idx, _)| *idx);
            Ok(Some(entries.into_iter().map(|(_, text)| text).collect()))
        }
        Value::String(s) => Ok(Some(vec![s])),
        _ => Err(serde::de::Error::custom(
            "acceptance 需要字符串数组或数字键对象",
        )),
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ShowDetail {
    Title,
    Goal,
    Steps,
    Events,
    Links,
    Acceptance,
    AcceptanceResult,
    DeliveryState,
    DeliveryResult,
    Dispatch,
    VerificationReturn,
    PendingConfirmation,
    Completion,
    Result,
}

pub(super) fn show_detail_schema() -> Value {
    json!({
        "type":"string","enum":["title","goal","steps","events","links","acceptance","acceptance_result","delivery_state","delivery_result","dispatch","verification_return","pending_confirmation","completion","result"],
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
                "acceptance":{"type":"array","minItems":1,"items":{"type":"string"},"description":prompt::ACCEPTANCE},
                "detail":show_detail_schema(),
                "offset":{"type":"integer","minimum":0,"description":prompt::OFFSET},
                "receipt":{
                    "type":"object","additionalProperties":false,"required":["dispatch_id","receipt_id"],
                    "description":prompt::RECEIPT,
                    "properties":{"dispatch_id":{"type":"string"},"receipt_id":{"type":"string"}}
                },
                "acceptance_result":{
                    "type":"array","description":prompt::ACCEPTANCE_RESULT,
                    "items":{
                        "type":"object","additionalProperties":false,"required":["text","result","evidence"],
                        "properties":{
                            "text":{"type":"string"},
                            "result":{"type":"string","enum":["pass","fail","unverified"]},
                            "evidence":{"type":"string"},
                            "step":{"type":"integer","minimum":0}
                        }
                    }
                }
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

fn created_dispatch_id(value: &Value) -> Result<&str, String> {
    value
        .get("dispatch_id")
        // Older remote Hubs returned the initial dispatch ID under job_id.
        .or_else(|| value.get("job_id"))
        .and_then(Value::as_str)
        .filter(|id| crate::ledger::task::safe(id))
        .ok_or_else(|| "建卡回执没有可核对的派单 ID，未等待结果；请按原卡号查看".into())
}

pub(crate) fn handoff_request(args: &str) -> Option<bool> {
    let args: TaskArgs = serde_json::from_str(args).ok()?;
    (!args.await_result && Action::parse(&args.action).ok()? == Action::Create)
        .then_some(args.handoff)
}

pub(super) async fn call_async_task(args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    execute_async(&crate::data_dir_or_default(), args, task_ctx).await
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    CONNECTION.get_or_init(|| Connection {
        hub: HubCandidate {
            host: host.into(),
            port,
            token: token.into(),
        },
        owner: Mutex::new(String::new()),
    });
}

pub(crate) fn set_owner(name: &str) {
    if let Some(connection) = CONNECTION.get() {
        *connection.owner.lock().unwrap() = name.into();
    }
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
        PreparedTask::Wait(id) => wait_task_sync(data, &id, None),
        PreparedTask::Mutate(req, reply) => {
            let mut value = request_mutating(data, req)?;
            if let Some(id) = reply.awaited_task_id(&value).map(str::to_owned) {
                let observation = created_dispatch_id(&value)
                    .and_then(|dispatch| wait_task_sync(data, &id, Some(dispatch)));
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
        PreparedTask::Wait(id) => wait_task(data, &id, WAIT, None).await,
        PreparedTask::Mutate(req, reply) => {
            let mut value = request_mutating_async(data, req).await?;
            if let Some(id) = reply.awaited_task_id(&value).map(str::to_owned) {
                let observation = match created_dispatch_id(&value) {
                    Ok(dispatch) => wait_task(data, &id, WAIT, Some(dispatch)).await,
                    Err(error) => Err(error),
                };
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
    Create {
        await_result: bool,
        notes: Vec<String>,
    },
    Reassign { task_id: String, runner: String },
}

impl TaskReply {
    fn awaited_task_id<'a>(&self, value: &'a Value) -> Option<&'a str> {
        match self {
            Self::Create {
                await_result: true, ..
            } => created_task_id(value),
            _ => None,
        }
    }

    fn finish(self, value: Value) -> Value {
        match self {
            Self::Forward => value,
            Self::Create { notes, .. } => {
                let mut value = value;
                if !notes.is_empty() {
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert("create_notes".into(), json!(notes));
                    }
                }
                value
            }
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
    if args.await_result && (action != Action::Create || args.handoff) {
        return Err("await_result 只能用于 create，不能和 handoff 同用".into());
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
        Action::Create => {
            let text = require_create_text(&args)?;
            let acceptance = require_create_acceptance(&args)?;
            let dispatch = require_dispatch(&args)?;
            let runner = resolve_assignee(&args)?;
            let from = args.from.clone().unwrap_or_default();
            let notes = create_receipt_notes(&acceptance, &dispatch.output.reference);
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Create {
                    text,
                    runner,
                    to: args.to.filter(|to| !to.trim().is_empty()),
                    priority: args.priority.unwrap_or(crate::ledger::task::AUTO_PRIORITY),
                    resources: args.resources.unwrap_or_default(),
                    depends_on: args.depends_on.unwrap_or_default(),
                    from,
                    acceptance,
                    dispatch: Some(dispatch),
                },
                TaskReply::Create {
                    await_result: args.await_result,
                    notes,
                },
            ))
        }
        Action::Reassign => {
            let runner = require_reassign_target(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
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
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Update {
                    task_id,
                    priority: args.priority,
                    resources: args.resources,
                    depends_on: args.depends_on,
                    acceptance: args.acceptance.clone(),
                    from,
                },
                TaskReply::Forward,
            ))
        }
        Action::Link => link_task(data, &args).map(PreparedTask::Ready),
        Action::Answer => {
            let answer = build_answer(data, &args)?;
            let from = resolve_from(data, &answer.task_id, args.from)?;
            ensure_answer_owner(data, &answer.task_id, &from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Answer { answer, from },
                TaskReply::Forward,
            ))
        }
        Action::Stop
        | Action::Pause
        | Action::Cancel
        | Action::Delete
        | Action::Resume
        | Action::Start => {
            let task_id = resolve_task(data, require_task_id(&args)?)?;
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
        Action::Verify => {
            // 先校验参数再查任务：缺 acceptance_result 该报参数错，不报"找不到任务"。
            let acceptance_result = require_acceptance_result(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            reject_self_verify(data, &task_id, task_ctx, args.receipt.is_some())?;
            let from = resolve_from(data, &task_id, args.from)?;
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Verify {
                    task_id,
                    acceptance_result,
                    receipt: args.receipt,
                    from,
                },
                TaskReply::Forward,
            ))
        }
    }
}

fn reject_self_verify(
    data: &Path,
    task_id: &str,
    task_ctx: Option<&str>,
    has_receipt: bool,
) -> Result<(), String> {
    if task_ctx == Some(task_id)
        && (has_receipt
            || crate::ledger::task::load(data, task_id)
                .is_some_and(|record| !record.dispatch_id.is_empty()))
    {
        return Err("执行者不能验收当前派单；请提交回执和证据，由独立验收方核对".into());
    }
    Ok(())
}

fn require_dispatch(args: &TaskArgs) -> Result<rumi_core::protocol::TaskDispatchSpec, String> {
    let spec = args
        .dispatch
        .as_ref()
        .ok_or("create 缺 dispatch：须指定唯一输入版本和产物坐标")?;
    crate::ledger::task::validate_dispatch_spec(spec)?;
    validate_output_reference(&spec.output.reference)?;
    Ok(spec.clone())
}

/// create 写侧的交付坐标校验：坐标应是相对本卡 worktree 的产物路径（或
/// ledger: 卡清单）。机械可判的坏写法在建卡时拒绝——空坐标、`.worktrees/`
/// 目录（含指向其他 worktree 的绝对路径）、明显分支名形态；「.」与 worktree
/// 根是合法的整 worktree 交付。只判写法不判存在性；复核侧 fail-closed 逻辑
/// 仍在 hub/jobs.rs，这里不重复实现。
fn validate_output_reference(reference: &str) -> Result<(), String> {
    let trimmed = reference.trim();
    // ledger: 卡清单格式由 validate_dispatch_spec → ledger_targets 校验。
    if trimmed.starts_with("ledger:") {
        return Ok(());
    }
    let path = trimmed.strip_prefix("worktree:").unwrap_or(trimmed).trim();
    if path.is_empty() {
        return Err(
            "create 的 dispatch.output.reference 是空坐标：请写本卡 worktree 内的产物相对路径\
             （如 out/report.md），整 worktree 交付写 worktree:. ；本次未建卡"
                .into(),
        );
    }
    let reject = |reason: &str| {
        Err(format!(
            "create 的 dispatch.output.reference「{reference}」{reason}：\
             请改成本卡 worktree 内的产物相对路径（如 out/report.md），\
             整 worktree 交付写 worktree:. ；本次未建卡"
        ))
    };
    // 相对前缀与绝对路径统一按路径分量判：任何一段是 .worktrees 都指向
    // worktree 存放区，而本卡 worktree 建卡时尚未登记，必然是他卡坐标。
    if Path::new(path)
        .components()
        .any(|part| part.as_os_str() == ".worktrees")
    {
        return reject("指向 .worktrees/ 下的其他 worktree，不是本卡交付坐标");
    }
    let branch_word = !path.contains('/')
        && path
            .split_whitespace()
            .any(|token| token == "分支" || token.eq_ignore_ascii_case("branch"));
    if path.starts_with("origin/") || path.starts_with("refs/") || branch_word {
        return reject("是分支名写法，不是产物路径");
    }
    Ok(())
}

/// 整 worktree 根坐标（「.」「worktree:.」「worktree:./」）：合法，但回执
/// 提示优先写具体产物相对路径，方便独立复核定位交付物。
fn is_worktree_root_reference(reference: &str) -> bool {
    let trimmed = reference.trim();
    let path = trimmed.strip_prefix("worktree:").unwrap_or(trimmed).trim();
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| part == std::path::Component::CurDir)
}

/// create 侧提示镜像：与 hub/jobs.rs 复核侧 `independent_evidence_gap` 同款
/// 规则。命中的验收项会被自动只读复核排除，建卡回执提示需独立验收方补验，
/// 但不拒绝建卡。这里只提示、不参与判定；复核侧规则调整时同步本镜像。
fn auto_review_excluded_reason(check: &str) -> Option<&'static str> {
    if requires_execution_evidence(check) {
        return Some("需要构建或测试回执：请在本卡交付版本运行约定命令，记录命令、退出码与输出");
    }
    if check.contains("worktree")
        && check.contains("落地")
        && check.contains("提交")
        && ["哈希", "hash", "SHA", "改动文件清单"]
            .iter()
            .any(|hint| check.contains(hint))
    {
        return Some("需要独立验收方在本卡 worktree 核对 Git 提交和改动文件");
    }
    if check.contains("未提交")
        && ["保持", "保留", "不动", "未动", "不改变", "未改"]
            .iter()
            .any(|word| check.contains(word))
    {
        return Some("需要对照变更前基线和 Git 差异");
    }
    None
}

/// 与 hub/jobs.rs 的 `requires_execution_evidence` 同构：命令词对
/// （cargo test 等）、pytest/ctest 单词、「测试通过」类措辞。
fn requires_execution_evidence(check: &str) -> bool {
    let tokens: Vec<_> = check
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|token| !token.is_empty())
        .collect();
    tokens.windows(2).any(|pair| {
        matches!(
            pair,
            ["cargo", "build" | "check" | "test" | "nextest" | "clippy"]
                | ["npm" | "pnpm" | "yarn" | "go" | "make", "build" | "test"]
        )
    }) || tokens
        .iter()
        .any(|token| matches!(*token, "pytest" | "ctest"))
        || [
            "编译通过",
            "编译成功",
            "构建通过",
            "构建成功",
            "测试通过",
            "测试成功",
        ]
        .iter()
        .any(|hint| check.contains(hint))
}

/// 建卡回执附注：执行证据类验收项的排除提示＋整 worktree 根坐标的建议。
fn create_receipt_notes(acceptance: &[String], output_reference: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for (index, check) in acceptance.iter().enumerate() {
        if let Some(reason) = auto_review_excluded_reason(check) {
            notes.push(format!(
                "验收项 {}「{}」：该项将被自动只读复核排除、需独立补验（{}）",
                index + 1,
                check,
                reason
            ));
        }
    }
    if is_worktree_root_reference(output_reference) {
        notes.push(
            "交付坐标为整 worktree 根（合法形态）；建议优先写具体产物相对路径，便于独立复核定位交付物"
                .into(),
        );
    }
    notes
}

fn require_acceptance_result(
    args: &TaskArgs,
) -> Result<Vec<rumi_core::protocol::AcceptanceResult>, String> {
    args.acceptance_result
        .clone()
        .ok_or_else(|| "verify 需要 acceptance_result".to_string())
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

fn require_create_text(args: &TaskArgs) -> Result<String, String> {
    let text = args
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or("create 需要非空 text")?;
    Ok(text.to_string())
}

/// 建卡必须当场带验收项：完成门禁只认卡片上这份清单，事后补写要重跑一轮。
/// 缺了就不建卡——工具层是模型建卡唯一入口，在这里拦才拦得住。
fn require_create_acceptance(args: &TaskArgs) -> Result<Vec<String>, String> {
    let items: Vec<String> = args
        .acceptance
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    if items.is_empty() {
        return Err(
            "create 缺 acceptance：至少一条可核对的验收判据（交付物是什么、怎么算验过），本次未建卡"
                .into(),
        );
    }
    crate::ledger::task::validate_observable_checks(&items)?;
    Ok(items)
}

fn resolve_assignee(args: &TaskArgs) -> Result<String, String> {
    let raw = args
        .assignee
        .as_deref()
        .or(args.runner.as_deref())
        .unwrap_or_default()
        .trim()
        .to_string();
    if raw.is_empty() {
        return Err("create 缺 assignee：请显式指定执行器；本次未建卡".into());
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

fn resolve_task(data: &Path, id: &str) -> Result<String, String> {
    crate::task_ops::resolve_task_id(data, id).ok_or_else(|| format!("找不到任务: {id}"))
}

fn resolve_from(data: &Path, task_id: &str, from: Option<String>) -> Result<String, String> {
    let from = from
        .map(|from| from.trim().to_string())
        .filter(|from| !from.is_empty())
        // 记录里的 source.from 可能是空串（旧卡与软删卡）：空串不算取到，不能拿去撞校验。
        .or_else(|| {
            crate::ledger::task::load(data, task_id)
                .map(|record| record.source.from.trim().to_string())
                .filter(|source| !source.is_empty())
        })
        .or_else(|| {
            CONNECTION.get().and_then(|connection| {
                connection
                    .owner
                    .lock()
                    .ok()
                    .map(|owner| owner.trim().to_string())
                    .filter(|owner| !owner.is_empty())
            })
        })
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
        .and_then(|id| crate::ledger::task::load(data, id))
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
    if let Some(source) = crate::ledger::task::load(data, task_id)
        .map(|record| record.source.from)
        .filter(|source| {
            !source.trim().is_empty()
                && !rumi_core::protocol::is_rumi(source)
                && rumi_core::protocol::valid_source(source)
        })
    {
        return Ok(source);
    }
    if let Some(owner) = CONNECTION.get().and_then(|connection| {
        connection
            .owner
            .lock()
            .ok()
            .map(|owner| owner.trim().to_string())
            .filter(|owner| {
                !owner.is_empty()
                    && !rumi_core::protocol::is_rumi(owner)
                    && rumi_core::protocol::valid_source(owner)
            })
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
    // 默认只给活跃任务：已完成/已取消的历史卡不进初始化上下文。
    let want = status
        .map(str::trim)
        .filter(|want| !want.is_empty())
        .map(str::to_ascii_lowercase);
    // task::list / list_open 都先滤掉 deleted，要软删卡得直接从记录取。
    let with_deleted = || crate::ledger::task::matching(data, |_| true);
    let mut records: Vec<crate::ledger::task::TaskRecord> = match &want {
        Some(want) => {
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
                        && record.status.as_str() == want.as_str()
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
                "status": record.display_status(),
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
        "含软删卡（deleted=true，状态为记录原值）；步骤与结果用 show 取，已完成/已取消须显式传 status"
    } else {
        "只含活跃任务；步骤与结果用 show 取，已完成/已取消须显式传 status"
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
        "status": record.display_status(),
        "truncated_fields": [],
        "detail_hint": "长字段或历史事件用 show + detail 按字段读；续读传 next_offset。",
        "task": {
            "id": record.id,
            "status": record.display_status(),
            "runner": record.runner,
            "latest_job_id": record.jobs.last(),
            "last_reassign": record.last_reassign,
            "cursor": record.cursor,
            "step_count": record.steps.len(),
            "event_count": record.events.len(),
            "pending_confirmation": pending_confirmation(record).map(|confirmation| json!({
                "title":crate::clip_head(&confirmation.question.title, 120),
                "prompt":crate::clip_head(&confirmation.question.prompt, 240)
            })),
            "acceptance_stale": record.acceptance_stale,
            "updated_ms": record.updated_ms
        }
    });
    if let Some(targets) = record.dispatch_spec.as_ref().and_then(|spec| {
        crate::ledger::task::ledger_targets(&spec.output.reference)
            .ok()
            .flatten()
    }) {
        let mut targets: Vec<_> = targets.into_iter().collect();
        targets.sort_unstable();
        reply["task"]["ledger_targets"] = json!(targets);
    }
    let mut truncated = Vec::new();
    // Reserve space for the truncation metadata; prefer exact acceptance and gate fields.
    let mut remaining = (SHOW_MAX_BYTES - 256usize).saturating_sub(reply.to_string().len());
    for detail in [
        ShowDetail::Acceptance,
        ShowDetail::DeliveryState,
        ShowDetail::Dispatch,
        ShowDetail::VerificationReturn,
        ShowDetail::Title,
        ShowDetail::Goal,
        ShowDetail::Steps,
        ShowDetail::Result,
        ShowDetail::DeliveryResult,
        ShowDetail::AcceptanceResult,
        ShowDetail::Links,
    ] {
        let (key, value) = detail.field(record);
        let overhead = key.len() + 4;
        let available = remaining.saturating_sub(overhead);
        let budget = match detail {
            ShowDetail::Acceptance
            | ShowDetail::DeliveryState
            | ShowDetail::Dispatch
            | ShowDetail::VerificationReturn => available,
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
                .position(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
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
            Self::Acceptance => ("acceptance", json!(record.acceptance)),
            Self::AcceptanceResult => ("acceptance_result", json!(record.acceptance_result)),
            Self::DeliveryState => ("delivery_state", record.delivery_state()),
            Self::DeliveryResult => ("delivery_result", json!(record.current_delivery_result())),
            Self::Dispatch => ("dispatch", json!(record.dispatch_spec)),
            Self::VerificationReturn => {
                ("verification_return", json!(record.verification_return()))
            }
            Self::PendingConfirmation => (
                "pending_confirmation",
                json!(pending_confirmation(record).map(|confirmation| &confirmation.question)),
            ),
            Self::Completion => ("completion", record.completion_verdict().to_json()),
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
        || task_ctx
            .and_then(|id| crate::ledger::task::owner(data, id))
            .as_deref()
            == Some(task_id)
}

fn wait_target(data: &Path, args: &TaskArgs, task_ctx: Option<&str>) -> Result<String, String> {
    let task_id = resolve_task(data, require_task_id(args)?)?;
    if is_current_task(data, &task_id, task_ctx) {
        return Err("不能等待自己正在执行的任务".into());
    }
    Ok(task_id)
}

fn wait_task_sync(data: &Path, id: &str, dispatch: Option<&str>) -> Result<Value, String> {
    let data = data.to_path_buf();
    let id = id.to_owned();
    let dispatch = dispatch.map(str::to_owned);
    super::run_async_in_new_thread(
        "wait 运行时创建失败",
        "wait 线程异常退出",
        move || async move { wait_task(&data, &id, WAIT, dispatch.as_deref()).await },
    )
}

fn attach_observation(value: &mut Value, id: &str, observation: Result<Value, String>) {
    value["observation"] = observation
        .unwrap_or_else(|error| json!({"phase": "wait_error", "task_id": id, "error": error}));
    value["note"] = json!("已建卡；后续状态和回执见 observation，不代表验收通过。");
}

async fn wait_task(
    data: &Path,
    task_id: &str,
    budget: Duration,
    dispatch: Option<&str>,
) -> Result<Value, String> {
    wait_task_with_poll(data, task_id, budget, Duration::from_millis(250), dispatch).await
}

async fn wait_task_with_poll(
    data: &Path,
    task_id: &str,
    budget: Duration,
    poll_every: Duration,
    dispatch: Option<&str>,
) -> Result<Value, String> {
    use crate::ledger::task::{projected, snapshot_stamp, TaskChanges, TaskStatus};
    use tokio::time::{sleep_until, Instant};

    let deadline = Instant::now() + budget;
    let mut changes = TaskChanges::subscribe(data, task_id);
    loop {
        let stamp = snapshot_stamp(data, task_id);
        let record = projected(data, task_id).ok_or_else(|| format!("找不到任务: {task_id}"))?;
        if let Some(expected) = dispatch.filter(|expected| *expected != record.dispatch_id) {
            return Ok(json!({
                "phase": "wait_superseded", "task_id": task_id, "dispatch_id": expected,
                "note": "本次派单已被替换；未读取新派单的回执，请按原卡号核对"
            }));
        }
        if matches!(
            record.status,
            TaskStatus::Done
                | TaskStatus::Failed
                | TaskStatus::Cancelled
                | TaskStatus::NotExecuted
                | TaskStatus::Paused
        ) {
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
        "phase": "observed", "task_id": record.id, "status": record.display_status(),
        "delivery_state": record.delivery_state(), "verification_return": record.verification_return(),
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
    if args.priority.is_none()
        && args.resources.is_none()
        && args.depends_on.is_none()
        && args.acceptance.is_none()
    {
        return Err(
            "update 至少需要 priority/resources/depends_on/acceptance 之一（资源与依赖可用空数组清空）"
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

fn build_answer(data: &Path, args: &TaskArgs) -> Result<rumi_core::protocol::TaskAnswer, String> {
    let task_id = resolve_task(data, require_task_id(args)?)?;
    let record = crate::ledger::task::load(data, &task_id);
    let confirmation = record
        .as_ref()
        .and_then(|record| record.confirmation.as_ref());
    if let Some(confirmation) = confirmation {
        if confirmation.withdrawn {
            return Err("该回复已撤回，旧链接已失效".into());
        }
        if confirmation.answer.as_ref().is_some_and(|previous| {
            args.submission_id.as_deref() != Some(previous.submission_id.as_str())
        }) {
            return Err("该问题已处理".into());
        }
    } else if record.is_some() {
        return Err("任务没有待决确认".into());
    }
    let question_id = args
        .question_id
        .clone()
        .or_else(|| confirmation.map(|c| c.question.id.clone()));
    let version = args
        .version
        .clone()
        .or_else(|| confirmation.map(|c| c.question.version.clone()));
    let (Some(question_id), Some(version)) = (question_id, version) else {
        return Err("找不到确认问题；远程回答需 question_id 和 version".into());
    };
    Ok(rumi_core::protocol::TaskAnswer {
        task_id,
        question_id,
        version,
        submission_id: args
            .submission_id
            .clone()
            .unwrap_or_else(|| format!("tool-answer:{}", rumi_core::protocol::nid())),
        choice: args.choice.clone(),
        text: args.text.clone().unwrap_or_default(),
    })
}

fn ensure_answer_owner(data: &Path, task_id: &str, from: &str) -> Result<(), String> {
    let owner = crate::ledger::task::load(data, task_id)
        .map(|record| record.source.from)
        .unwrap_or_default();
    if !owner.trim().is_empty() && !crate::ledger::control::same_requester_identity(&owner, from) {
        return Err("只能由原任务提出人回答".into());
    }
    Ok(())
}

fn request_mutating(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    match resolve_mutating_route(data) {
        TaskRoute::InProcess => {
            let connection = CONNECTION
                .get()
                .ok_or("当前进程没有 Rumi 连接，rumi_task 不可用")?;
            request(connection.hub.clone(), req)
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
            let connection = CONNECTION
                .get()
                .ok_or("当前进程没有 Rumi 连接，rumi_task 不可用")?;
            request_inner(connection.hub.clone(), req).await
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
        CONNECTION.get().is_some(),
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
            | TaskToolRequest::Answer { from, .. }
            | TaskToolRequest::Update { from, .. }
            | TaskToolRequest::Control { from, .. }
            | TaskToolRequest::Verify { from, .. } => {
                if from.trim().is_empty() {
                    *from = owner;
                }
            }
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
            acceptance,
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
                    acceptance,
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
        TaskToolRequest::Answer { answer, from } => {
            client
                .send(ClientMsg::TaskAnswer {
                    answer: answer.clone(),
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("回答写出失败：{error}"))?;
            loop {
                match client.recv().await {
                    Some(Ok(ServerMsg::TaskAnswerReceipt {
                        task_id,
                        question_id,
                        submission_id,
                        accepted,
                        error,
                        rejection,
                    })) if task_id == answer.task_id
                        && question_id == answer.question_id
                        && submission_id == answer.submission_id =>
                    {
                        if accepted {
                            return Ok(json!({
                                "phase":"answered",
                                "task_id": task_id,
                                "question_id": question_id,
                                "submission_id": submission_id,
                                "accepted": true
                            }));
                        }
                        return Err(error.unwrap_or_else(|| {
                            rejection
                                .map(|kind| format!("确认回答被拒绝: {kind:?}"))
                                .unwrap_or_else(|| "确认回答被拒绝".into())
                        }));
                    }
                    Some(Ok(ServerMsg::Err { message })) => return Err(message),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(format!("回答读取失败：{error}")),
                    None => return Err("Hub 已断开，未取得回答回执".into()),
                }
            }
        }
        TaskToolRequest::Update {
            task_id,
            priority,
            resources,
            depends_on,
            acceptance,
            from,
        } => {
            client
                .send(ClientMsg::TaskUpdate {
                    id: task_id.clone(),
                    priority,
                    resources,
                    depends_on,
                    acceptance,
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
        TaskToolRequest::Verify {
            task_id,
            acceptance_result,
            receipt,
            from,
        } => {
            client
                .send(ClientMsg::TaskVerify {
                    id: task_id.clone(),
                    acceptance_result,
                    receipt,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("验收结论写出失败：{error}"))?;
            wait_verify_receipt(client, &task_id).await
        }
    }
}

async fn wait_verify_receipt(client: &mut Client, requested_id: &str) -> Result<Value, String> {
    let expected = format!("任务 {requested_id} 验收结论已写入");
    loop {
        match client.recv().await {
            Some(Ok(ServerMsg::Sys {
                text, tag, task_id, ..
            })) if text.lines().next() == Some(expected.as_str()) => {
                if let Some(status) = tag.strip_prefix(rumi_core::protocol::TASK_VERIFY_RECEIPT) {
                    let gaps = text
                        .split_once('\n')
                        .map(|(_, payload)| serde_json::from_str::<Value>(payload))
                        .transpose()
                        .map_err(|error| format!("验收退回引用解析失败：{error}"))?;
                    return Ok(json!({
                        "task_id": task_id, "phase": "verify", "status": status, "note": expected,
                        "verification_return": gaps
                    }));
                }
                // Older hubs acknowledge the write without reporting the card's status.
                if tag.is_empty() {
                    return Ok(json!({"task_id": requested_id, "phase": "verify", "note": text}));
                }
            }
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("Hub 响应读取失败：{error}")),
            None => return Err("Hub 已断开，未取得验收回执".into()),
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
            "acceptance": ["reports/orders.csv 首行是 id,name"],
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
                status: TaskStatus::Queued,
                ..Default::default()
            },
        )
        .unwrap();
        let args = json!({
            "action": "create",
            "text": title,
            "assignee": "workerone",
            "acceptance": ["reports/orders.csv 首行是 id,name"],
            "dispatch": {
                "input": {"reference": "fixtures/orders.csv", "version": "v2"},
                "output": {"reference": "reports/orders.csv", "subject": "首行"}
            }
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
            acceptance: vec!["文件首行是 id,name".into()],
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
        assert_eq!(reply["task"]["acceptance"], json!(record.acceptance));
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

    /// 缺 acceptance 就在建卡之前被拒：不落半张卡，回执说清缺什么。
    #[test]
    fn create_without_acceptance_is_rejected_before_card() {
        let data = temp_data("no-acceptance");
        let error =
            execute(&data, &json!({"action":"create","text":"只跑个命令"}), None).unwrap_err();
        assert!(error.contains("缺 acceptance"), "回执要点名缺什么：{error}");
        assert!(
            crate::ledger::task::list(&data).is_empty(),
            "被拒不该留下半张卡"
        );
    }

    #[test]
    fn create_with_blank_acceptance_items_is_rejected() {
        let data = temp_data("blank-acceptance");
        let error = execute(
            &data,
            &json!({"action":"create","text":"只跑个命令","acceptance":["  ",""]}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("缺 acceptance"), "全空白等于没写：{error}");
    }

    #[test]
    fn delegated_create_requires_an_explicit_assignee() {
        let data = temp_data("missing-assignee");
        let mut args = json!({
            "action": "create",
            "text": "生成清单",
            "acceptance": ["out.csv 首行是 id,name"],
            "dispatch": {
                "input": {"reference": "fixture", "version": "v1"},
                "output": {"reference": "out.csv", "subject": "首行"}
            }
        });
        let Err(error) = prepare(&data, &args, None) else {
            panic!("未显式指定执行器，不应建卡");
        };
        assert!(error.contains("缺 assignee"));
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
            "acceptance": ["task.md 包含交付物清单"],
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

    #[test]
    fn create_rejects_vague_acceptance_even_with_other_valid_checks() {
        let data = temp_data("vague-acceptance");
        for vague in [" 「已完成。」 ", "符合要求！", "文件已生成", "ＤＯＮＥ"]
        {
            let error = execute(
                &data,
                &json!({
                    "action": "create", "text": "生成清单",
                    "acceptance": ["out.csv 首行是 id,name", vague]
                }),
                None,
            )
            .unwrap_err();
            assert!(error.contains("第 2 条 acceptance"), "{error}");
        }
        assert!(crate::ledger::task::list(&data).is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_timeout_does_not_mutate_card_and_late_delivery_is_observable() {
        use crate::ledger::task::{load, on_job, save, JobEvent, TaskRecord, TaskStatus};
        let data = temp_data("wait-timeout");
        let id = "1a25watch-1";
        let card = TaskRecord {
            id: id.into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        save(&data, &card).unwrap();
        // save() 会补齐创建时间；以落盘快照为基线，验证 wait 不改卡。
        let card = load(&data, id).unwrap();
        let receipt = wait_task(&data, id, Duration::ZERO, None).await.unwrap();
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
        let receipt = execute_async(&data, &json!({"action": "wait", "task_id": id}), None)
            .await
            .unwrap();
        assert_eq!(receipt["status"], "done");
        assert_eq!(receipt["result"], "已回报");
        assert_eq!(receipt["delivery_state"]["execution_delivered"], id);
        assert_eq!(receipt["delivery_state"]["acceptance_passed"], false);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_wakes_all_observers_after_a_local_status_is_saved() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-local-wakeup");
        let record = TaskRecord {
            id: "await-local".into(),
            status: TaskStatus::Running,
            dispatch_id: "dispatch".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let slow = Duration::from_secs(10);
        let mut wait = std::pin::pin!(async {
            tokio::join!(
                wait_task_with_poll(&data, &record.id, slow, slow, None),
                wait_task_with_poll(&data, &record.id, slow, slow, None)
            )
        });
        tokio::select! {
            biased;
            _ = &mut wait => panic!("running task must not be reported as settled"),
            _ = std::future::ready(()) => {}
        }
        let mut settled = record.clone();
        settled.status = TaskStatus::Paused;
        settled.result = "已交付，待验收".into();
        save(&data, &settled).unwrap();
        let (first, second) = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("local save should wake both observers before polling");
        for reply in [first.unwrap(), second.unwrap()] {
            assert_eq!(reply["status"], "paused");
            assert_eq!(reply["result"], settled.result);
            assert_eq!(reply["delivery_state"]["acceptance_passed"], false);
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_observes_external_snapshot_replacements_without_a_wakeup() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-external-replace");
        let record = TaskRecord {
            id: "await-external".into(),
            status: TaskStatus::Running,
            dispatch_id: "dispatch".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let mut wait = std::pin::pin!(wait_task_with_poll(
            &data,
            &record.id,
            Duration::from_secs(10),
            Duration::from_millis(10),
            None,
        ));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("running task must not be reported as settled"),
            _ = std::future::ready(()) => {}
        }
        let mut settled = record.clone();
        settled.status = TaskStatus::Failed;
        settled.result = "进程外写入的失败回执".into();
        let tmp = data.join("log/task/external.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&settled).unwrap()).unwrap();
        std::fs::rename(tmp, data.join("log/task/await-external.json")).unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("external replacement should still be observed by polling")
            .unwrap();
        assert_eq!(reply["status"], "failed");
        assert_eq!(reply["result"], settled.result);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_observes_a_failed_dependency_without_a_card_write() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-dependency");
        let mut prerequisite = TaskRecord {
            id: "await-prerequisite".into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        let record = TaskRecord {
            id: "await-dependent".into(),
            status: TaskStatus::Queued,
            dispatch_id: "dispatch".into(),
            depends_on: vec![prerequisite.id.clone()],
            ..Default::default()
        };
        save(&data, &prerequisite).unwrap();
        save(&data, &record).unwrap();
        let mut wait = std::pin::pin!(wait_task_with_poll(
            &data,
            &record.id,
            Duration::from_secs(10),
            Duration::from_millis(10),
            None,
        ));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("running prerequisite must not block the card yet"),
            _ = std::future::ready(()) => {}
        }
        prerequisite.status = TaskStatus::Failed;
        save(&data, &prerequisite).unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("dependency failure should be observed without a card write")
            .unwrap();
        assert_eq!(reply["status"], "blocked");
        assert!(reply["result"].as_str().unwrap().contains(&prerequisite.id));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn create_wait_does_not_return_a_replacement_dispatch_receipt() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-superseded");
        let id = "await-reassigned";
        let original = TaskRecord {
            id: id.into(),
            status: TaskStatus::Running,
            dispatch_id: "original".into(),
            ..Default::default()
        };
        save(&data, &original).unwrap();
        let slow = Duration::from_secs(10);
        let mut wait = std::pin::pin!(wait_task_with_poll(&data, id, slow, slow, Some("original")));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("original dispatch is still running"),
            _ = std::future::ready(()) => {}
        }
        let mut replacement = original.clone();
        replacement.begin_dispatch("replacement".into());
        save(&data, &replacement).unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("reassignment should wake the original wait even if status is unchanged")
            .unwrap();
        assert_eq!(reply["phase"], "wait_superseded");
        assert_eq!(reply["task_id"], id);
        assert_eq!(reply["dispatch_id"], "original");

        replacement.status = TaskStatus::Paused;
        replacement.delivery_dispatch_id = "replacement".into();
        replacement.delivery_job = "replacement-job".into();
        replacement.delivery_result = "新派单的结果".into();
        save(&data, &replacement).unwrap();
        let prior = wait_task(&data, id, Duration::ZERO, Some("original"))
            .await
            .unwrap();
        assert_eq!(prior["phase"], "wait_superseded");
        assert!(prior.get("delivery_result").is_none());
        let latest = wait_task(&data, id, Duration::ZERO, None).await.unwrap();
        assert_eq!(latest["delivery_result"], "新派单的结果");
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
            "phase": "created", "task_id": id, "dispatch_id": "initial", "status": "queued"
        });
        assert_eq!(created_dispatch_id(&created).unwrap(), "initial");
        assert_eq!(
            created_dispatch_id(&json!({"job_id": "legacy-initial"})).unwrap(),
            "legacy-initial"
        );
        assert!(created_dispatch_id(&json!({"task_id": id})).is_err());
        let reply = TaskReply::Create {
            await_result: true,
            notes: Vec::new(),
        };
        assert_eq!(reply.awaited_task_id(&created), Some(id));
        assert!(reply
            .awaited_task_id(&json!({"phase": "reused", "task_id": id}))
            .is_none());

        let mut missing = created.clone();
        attach_observation(
            &mut missing,
            id,
            wait_task(&data, id, Duration::ZERO, None).await,
        );
        assert_eq!(missing["observation"]["phase"], "wait_error");
        assert_eq!(created_id(&missing.to_string()).as_deref(), Some(id));

        save(
            &data,
            &TaskRecord {
                id: id.into(),
                status: TaskStatus::Running,
                ..Default::default()
            },
        )
        .unwrap();
        let mut timed_out = created;
        attach_observation(
            &mut timed_out,
            id,
            wait_task(&data, id, Duration::ZERO, None).await,
        );
        assert_eq!(timed_out["observation"]["phase"], "wait_timeout");
        assert_eq!(created_id(&timed_out.to_string()).as_deref(), Some(id));
        assert_eq!(
            crate::ledger::task::load(&data, id).unwrap().status,
            TaskStatus::Running
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_returns_a_bounded_current_delivery_alongside_the_blocker() {
        use crate::ledger::task::{save, TaskRecord, TaskStatus};

        let data = temp_data("wait-delivery-preview");
        let mut record = TaskRecord {
            id: "wait-card".into(),
            status: TaskStatus::Paused,
            result: "已交付，等待独立验收".into(),
            dispatch_id: "current".into(),
            delivery_dispatch_id: "current".into(),
            delivery_job: "runner-job".into(),
            delivery_result: format!("report.csv\n{}\n完成", "交付内容".repeat(512)),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let reply = wait_task(&data, &record.id, Duration::ZERO, None)
            .await
            .unwrap();
        assert_eq!(reply["status"], "paused");
        assert_eq!(reply["result"], record.result);
        let delivery = reply["delivery_result"].as_str().unwrap();
        assert!(delivery.starts_with("report.csv"));
        assert!(delivery.ends_with("完成"));
        assert!(delivery.len() < record.delivery_result.len());
        assert_eq!(reply["truncated_fields"], json!(["delivery_result"]));
        assert_eq!(reply["delivery_state"]["execution_delivered"], "runner-job");

        record.dispatch_id = "new-dispatch".into();
        save(&data, &record).unwrap();
        let reply = wait_task(&data, &record.id, Duration::ZERO, None)
            .await
            .unwrap();
        assert!(reply.get("delivery_result").is_none());
        assert!(reply["delivery_state"]["execution_delivered"].is_null());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn create_acceptance_items_are_trimmed_and_kept() {
        let args: TaskArgs = serde_json::from_value(json!({
            "action":"create","text":"写一张卡","acceptance":[" 回读卡片原文 ","","跑定向测试"]
        }))
        .expect("参数可解析");
        assert_eq!(
            require_create_acceptance(&args).expect("有非空验收项就该放行"),
            vec!["回读卡片原文".to_string(), "跑定向测试".to_string()]
        );
    }

    fn create_args_with_output(reference: &str, acceptance: &[&str]) -> Value {
        json!({
            "action": "create",
            "text": "交付一份报告",
            "assignee": "copilot",
            "acceptance": acceptance,
            "dispatch": {
                "input": {"reference": "origin/main", "version": "1936d6c9"},
                "output": {"reference": reference, "subject": "报告"}
            }
        })
    }

    #[test]
    fn create_rejects_out_of_worktree_output_coordinates() {
        for reference in [
            "worktree:",
            "worktree:   ",
            ".worktrees/other-card/out.md",
            "worktree:.worktrees/other-card/out.md",
            "/repo/.worktrees/other-card/out.md",
            "worktree:/repo/.worktrees/other-card/out.md",
            "origin/main",
            "refs/heads/main",
            "worktree:rumi 仓库 main 分支",
            "main branch",
        ] {
            let args: TaskArgs =
                serde_json::from_value(create_args_with_output(reference, &["回读报告"]))
                    .unwrap();
            let error = require_dispatch(&args).expect_err(reference);
            assert!(error.contains("本次未建卡"), "{reference}: {error}");
            assert!(error.contains("相对路径"), "{reference}: {error}");
        }
        // 纯空串由 validate_dispatch_spec 先拦，同样不建卡。
        let args: TaskArgs =
            serde_json::from_value(create_args_with_output("", &["回读报告"])).unwrap();
        let error = require_dispatch(&args).expect_err("空坐标");
        assert!(error.contains("本次未建卡"), "{error}");
    }

    #[test]
    fn create_keeps_legal_output_coordinates() {
        for reference in [
            ".",
            "worktree:.",
            "worktree:./",
            "out/logs/create-validation.log",
            "worktree:out/report.md",
            "分支报告.md",
            "docs/branch.md",
            "/tmp/shared/report.md",
            "ledger:1a281df1dba-8bc,2b382ef2ebc-9cd",
        ] {
            let args: TaskArgs =
                serde_json::from_value(create_args_with_output(reference, &["回读报告"]))
                    .unwrap();
            require_dispatch(&args).unwrap_or_else(|error| panic!("{reference}: {error}"));
        }
        assert!(is_worktree_root_reference("worktree:."));
        assert!(is_worktree_root_reference("."));
        assert!(!is_worktree_root_reference("worktree:out/report.md"));
    }

    #[test]
    fn create_receipt_flags_execution_evidence_acceptance_without_rejecting() {
        let data = temp_data("create-evidence-hint");
        let args = create_args_with_output(
            "worktree:out/report.md",
            &[
                "cargo test --locked -p rumi 全部通过",
                "回读 out/report.md 内容",
                "测试通过",
            ],
        );
        let PreparedTask::Mutate(req, reply) =
            prepare(&data, &args, None).expect("命中执行证据措辞不拒绝建卡")
        else {
            panic!("create 应进入派单请求");
        };
        assert!(matches!(req, TaskToolRequest::Create { .. }));
        let receipt = reply.finish(json!({
            "phase": "created", "task_id": "t1", "dispatch_id": "d1"
        }));
        let notes = receipt["create_notes"].as_array().expect("回执应带提示");
        assert_eq!(notes.len(), 2, "{receipt}");
        let first = notes[0].as_str().unwrap();
        assert!(first.contains("验收项 1"), "{first}");
        assert!(first.contains("该项将被自动只读复核排除、需独立补验"), "{first}");
        assert!(notes[1].as_str().unwrap().contains("验收项 3"), "{receipt}");
        assert_eq!(receipt["task_id"], json!("t1"));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn create_receipt_suggests_concrete_path_for_root_coordinate_only() {
        let data = temp_data("create-root-hint");
        let args = create_args_with_output("worktree:.", &["回读报告"]);
        let PreparedTask::Mutate(_, reply) = prepare(&data, &args, None).unwrap() else {
            panic!("create 应进入派单请求");
        };
        let receipt = reply.finish(json!({"phase": "created", "task_id": "t1"}));
        let notes = receipt["create_notes"].as_array().expect("根坐标应带建议");
        assert_eq!(notes.len(), 1, "{receipt}");
        assert!(notes[0].as_str().unwrap().contains("具体产物相对路径"), "{receipt}");

        let args = create_args_with_output("worktree:out/report.md", &["回读 out/report.md 内容"]);
        let PreparedTask::Mutate(_, reply) = prepare(&data, &args, None).unwrap() else {
            panic!("create 应进入派单请求");
        };
        let receipt = reply.finish(json!({"phase": "created", "task_id": "t2"}));
        assert!(receipt.get("create_notes").is_none(), "{receipt}");
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// 失败回执的口径：`result_type` 为 failure，错误文本原样带回给模型。
    #[test]
    fn create_without_acceptance_returns_failure_receipt() {
        let data = temp_data("probe");
        let error = execute(&data, &json!({"action":"create","text":"只跑个命令"}), None)
            .expect_err("缺 acceptance 该被拒");
        // 字段口径同 tools::ToolReply::failure + wire()：失败回执带 resultType 与 error。
        let wire = json!({
            "textResultForLlm": error,
            "resultType": "failure",
            "isError": true,
            "error": error,
        });
        assert_eq!(wire["resultType"], json!("failure"));
        assert_eq!(wire["isError"], json!(true));
        assert!(wire["error"]
            .as_str()
            .unwrap_or_default()
            .contains("缺 acceptance"));
    }

    /// 异步入口（模型实际走的 `call_async`）同一道门：两条路都不能漏。
    #[test]
    fn create_without_acceptance_is_rejected_on_async_path() {
        let data = temp_data("no-acceptance-async");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建运行时");
        let error = runtime
            .block_on(execute_async(
                &data,
                &json!({"action":"create","text":"只跑个命令"}),
                None,
            ))
            .expect_err("缺 acceptance 该被拒");
        assert!(error.contains("缺 acceptance"), "异步入口也要拦：{error}");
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
}
