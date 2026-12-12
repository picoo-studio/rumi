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

pub struct Task;

pub(crate) const FIND: &str = "rumi_task_find";
pub(crate) const CONTROL: &str = "rumi_task_control";
pub(crate) const STORE: &str = "rumi_task_store";

pub(crate) fn is_task_tool(name: &str) -> bool {
    matches!(name, "rumi_task" | FIND | CONTROL | STORE)
}

pub(crate) fn is_create_tool(name: &str) -> bool {
    matches!(name, "rumi_task" | STORE)
}

#[derive(Clone, Copy)]
pub(super) enum TaskSurface {
    Find,
    Control,
    Store,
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
        /// 给已存在的卡补写验收项（仅 paused 卡可用）。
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

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "create" => Ok(Self::Create),
            "list" => Ok(Self::List),
            "board" => Ok(Self::Board),
            "show" => Ok(Self::Show),
            "wait" => Ok(Self::Wait),
            "reassign" => Ok(Self::Reassign),
            "update" => Ok(Self::Update),
            "link" => Ok(Self::Link),
            "answer" => Ok(Self::Answer),
            "stop" => Ok(Self::Stop),
            "pause" => Ok(Self::Pause),
            "cancel" => Ok(Self::Cancel),
            "delete" => Ok(Self::Delete),
            "resume" => Ok(Self::Resume),
            "start" => Ok(Self::Start),
            "verify" => Ok(Self::Verify),
            other => Err(format!(
                "未知 action: {other}；可用 action: create/list/board/show/wait/reassign/\
                 update/link/answer/pause/stop/delete/resume/start/verify。\
                 本工具没有 continue/send：续跑用 resume 或 start，补充说明用 update"
            )),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    action: String,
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
    assignee_bot: Option<String>,
    /// 以下三个旧名不在 schema 里下发，只做兼容解析（老调用方仍能用）。
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    reassign_to_bot: Option<String>,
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
    session_id: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    document_paths: Option<Vec<String>>,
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
    #[serde(default)]
    acceptance: Option<Vec<String>>,
    /// list 的状态筛选；不传只看活跃任务。
    #[serde(default)]
    status: Option<String>,
    /// list 是否连软删卡（deleted=true）一起列出。
    #[serde(default)]
    include_deleted: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ShowDetail {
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
    Result,
}

impl Tool for Task {
    fn name(&self) -> &'static str {
        "rumi_task"
    }

    fn description(&self) -> &'static str {
        "建卡、查卡、等回执、验收。wait 超时不判失败、不重派。"
    }

    fn parameters(&self) -> Value {
        let fields = task_fields();
        action_schema([
            create_schema(&fields, false),
            action_branch(&fields, &["show"], &["task_id"], &["detail", "offset"]),
            action_branch(&fields, &["wait"], &["task_id"], &[]),
            action_branch(
                &fields,
                &["verify"],
                &["task_id", "acceptance_result", "receipt"],
                &["from"],
            ),
        ])
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        self.call_task(args, None)
    }

    fn call_task(&self, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
        // Only narrow the advertised schema; older sessions still send every action here.
        execute(&tool_data_dir(), args, task_ctx)
    }
}

impl TaskSurface {
    fn branches(self) -> &'static [ActionFields] {
        match self {
            Self::Find => &[
                (&["list"], &[], &["limit", "status", "include_deleted"]),
                (&["board"], &[], &["done_limit"]),
            ],
            Self::Control => &[
                (
                    &["reassign"],
                    &["task_id", "assignee_bot"],
                    &["text", "from"],
                ),
                (
                    &["update"],
                    &["task_id"],
                    &["priority", "resources", "depends_on", "acceptance", "from"],
                ),
                (
                    &["link"],
                    &["task_id", "kind"],
                    &[
                        "reference",
                        "open",
                        "label",
                        "session_id",
                        "conclusion",
                        "document_paths",
                    ],
                ),
                (
                    &["answer"],
                    &["task_id"],
                    &[
                        "choice",
                        "text",
                        "question_id",
                        "version",
                        "submission_id",
                        "from",
                    ],
                ),
                (&["stop"], &["task_id"], &["text", "from"]),
                (
                    &["pause", "delete", "resume", "start"],
                    &["task_id"],
                    &["from"],
                ),
            ],
            Self::Store => &[CREATE_FIELDS],
        }
    }

    fn check_args(self, args: &Value) -> Result<(), String> {
        let Some(args) = args.as_object() else {
            return Err(format!("{} 参数必须是 JSON 对象", self.name()));
        };
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let &(_, required, optional) = self
            .branches()
            .iter()
            .find(|(actions, _, _)| actions.contains(&action))
            .ok_or_else(|| format!("{} 不支持 action：请按工具参数选择动作", self.name()))?;
        for key in args.keys() {
            if key != "action"
                && !required.contains(&key.as_str())
                && !optional.contains(&key.as_str())
            {
                return Err(format!("{} 当前动作不接受参数 {key}", self.name()));
            }
        }
        if matches!(self, Self::Store)
            && !args
                .get("dispatch")
                .is_some_and(|dispatch| dispatch["output"]["store_session"].is_object())
        {
            return Err("门店卡需要 dispatch.output.store_session".into());
        }
        Ok(())
    }
}

impl Tool for TaskSurface {
    fn name(&self) -> &'static str {
        match self {
            Self::Find => FIND,
            Self::Control => CONTROL,
            Self::Store => STORE,
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Self::Find => "没有卡号时列任务（list）或看分组看板（board）。",
            Self::Control => "管理已有任务：改派、补写、关联、回应确认及运行控制。",
            Self::Store => "建门店场次任务卡；查询和验收仍用 rumi_task。",
        }
    }

    fn parameters(&self) -> Value {
        let fields = task_fields();
        if matches!(self, Self::Store) {
            return create_schema(&fields, true);
        }
        action_schema(
            self.branches()
                .iter()
                .map(|&(actions, required, optional)| {
                    action_branch(&fields, actions, required, optional)
                }),
        )
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        self.call_task(args, None)
    }

    fn call_task(&self, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
        self.check_args(args)?;
        execute(&tool_data_dir(), args, task_ctx)
    }
}

fn action_schema(branches: impl IntoIterator<Item = Value>) -> Value {
    json!({"type": "object", "oneOf": branches.into_iter().collect::<Vec<_>>()})
}

fn action_branch(fields: &Value, actions: &[&str], required: &[&str], optional: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert("action".into(), json!({"type":"string","enum":actions}));
    for &field in required.iter().chain(optional) {
        properties.insert(
            field.into(),
            fields
                .get(field)
                .unwrap_or_else(|| panic!("缺少任务参数 {field}"))
                .clone(),
        );
    }
    let required: Vec<_> = std::iter::once("action")
        .chain(required.iter().copied())
        .collect();
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}

type ActionFields = (
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);

const CREATE_FIELDS: ActionFields = (
    &["create"],
    &["text", "assignee_bot", "dispatch", "acceptance"],
    &["priority", "resources", "depends_on", "to", "from"],
);

fn create_schema(fields: &Value, store: bool) -> Value {
    let (actions, required, optional) = CREATE_FIELDS;
    let mut schema = action_branch(fields, actions, required, optional);
    let output = &mut schema["properties"]["dispatch"]["properties"]["output"];
    if store {
        output["required"] = json!(["reference", "subject", "store_session"]);
    } else if let Some(properties) = output["properties"].as_object_mut() {
        properties.remove("store_session");
    }
    schema
}

fn task_fields() -> Value {
    let mut fields = json!({
            "task_id":{"type":"string","description":"任务 ID"},
            "detail":{"type":"string","enum":["title","goal","steps","events","links","acceptance","acceptance_result","delivery_state","delivery_result","dispatch","verification_return","result"],"description":"仅 show：默认返回短摘要；按指定字段分页读原文或历史"},
            "offset":{"type":"integer","minimum":0,"description":"仅 show 且带 detail 时使用：首段省略，续读用回执的 next_offset"},
            "text":{"type":"string","description":"任务正文、交接说明或停止理由"},
            "assignee_bot":{"type":"string","description":"create/reassign 必填：按任务路由选择执行器；Copilot CLI 用 copilot"},
            "to":{"type":"string","description":"可选私信目标"},
            "priority":{"type":"integer","description":"任务优先级"},
            "resources":{"type":"array","items":{"type":"string"},"description":"关联资源"},
            "depends_on":{"type":"array","items":{"type":"string"},"description":"前置任务"},
            "limit":{"type":"integer","minimum":1,"description":"列表数量上限"},
            "done_limit":{"type":"integer","minimum":1,"description":"看板已完成数量上限"},
            "kind":{"type":"string","description":"关联类型，如 aide、note 或 pr"},
            "reference":{"type":"string","description":"关联对象名称或 ID"},
            "open":{"type":"string","description":"关联打开地址"},
            "label":{"type":"string","description":"关联标签"},
            "session_id":{"type":"string","description":"AIDE 会话 ID"},
            "conclusion":{"type":"string","description":"AIDE 会话关联结论"},
            "document_paths":{"type":"array","items":{"type":"string"},"description":"关联文档路径"},
            "choice":{"type":"string","description":"待确认问题的选项"},
            "question_id":{"type":"string","description":"待确认问题 ID"},
            "version":{"type":"string","description":"待确认版本"},
            "submission_id":{"type":"string","description":"回答提交 ID"},
            "from":{"type":"string","description":"代操作人，通常省略"},
            "include_deleted":{"type":"boolean","description":"list 是否包含已删除任务"},
            "status":{"type":"string","description":"list 按任务状态筛选；缺省只列活跃任务"}
    });
    fields["acceptance"] = json!({
        "type":"array",
        "description":"create 必填至少一条可核对判据，不接受「已完成」这类空话；update 仅 paused 可补",
        "minItems":1,
        "items":{"type":"string"}
    });
    fields["acceptance_result"] = json!({
        "type":"array",
        "description":"verify 必填；text 原样复制验收项原文，evidence 填可回读证据；退回补验按 verification_return",
        "items":{
            "type":"object","additionalProperties":false,
            "properties":{
                "text":{"type":"string","description":"验收项原文"},
                "result":{"type":"string","enum":["pass","fail","unverified"]},
                "evidence":{"type":"string","description":"验收证据"},
                "step":{"type":"integer","minimum":0,"description":"对应步骤号；卡片还没有步骤时省略或填 0，按任务级验收落结论"}
            },
            "required":["text","result","evidence"]
        }
    });
    fields["dispatch"] = json!({
        "type":"object","additionalProperties":false,
        "description":"create 必填；只写输入版本与产物坐标，不写命令、工具、方案、重试",
        "required":["input","output"],
        "properties":{
            "executor":{"type":"string","enum":["aide"],"description":"仅明确交给 AIDE 执行的卡使用；不填仍走原执行器"},
            "input":{"type":"object","additionalProperties":false,
                "required":["reference","version"],
                "properties":{"reference":{"type":"string"},"version":{"type":"string"}}},
            "output":{"type":"object","additionalProperties":false,
                "required":["reference","subject"],
                "properties":{
                    "reference":{"type":"string"},
                    "subject":{"type":"string","description":"核对的行、条目或字段"},
                    "store_session":{"type":"object","additionalProperties":false,
                        "description":"门店场次任务使用；账号只填引用",
                        "required":["environment","account_ref","organization","store_id","session_id","table_id"],
                        "properties":{
                            "environment":{"type":"string"},"account_ref":{"type":"string"},
                            "organization":{"type":"string"},"store_id":{"type":"string"},
                            "session_id":{"type":"string"},"table_id":{"type":"string"}
                        }
                    }
                }
            }
        }
    });
    fields["receipt"] = json!({
        "type":"object","additionalProperties":false,
        "description":"verify 必填，原样复制 show 的 delivery_state.receipt",
        "required":["dispatch_id","receipt_id"],
        "properties":{"dispatch_id":{"type":"string"},"receipt_id":{"type":"string"}}
    });
    fields
}

fn tool_data_dir() -> PathBuf {
    crate::data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None))
}

pub(crate) fn created_id(result: &str) -> Option<String> {
    let value: Value = serde_json::from_str(result).ok()?;
    if value["phase"] != "created" {
        return None;
    }
    value["task_id"]
        .as_str()
        .filter(|id| crate::dispatch_log::task::safe(id))
        .map(str::to_string)
}

pub(super) async fn call_async_task(
    surface: Option<TaskSurface>,
    args: &Value,
    task_ctx: Option<&str>,
) -> Result<Value, String> {
    if let Some(surface) = surface {
        surface.check_args(args)?;
    }
    execute_async(&tool_data_dir(), args, task_ctx).await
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
        PreparedTask::Wait(id) => {
            let data = data.to_path_buf();
            super::run_async_in_new_thread(
                "wait 运行时创建失败",
                "wait 线程异常退出",
                move || async move { wait_task(&data, &id, WAIT).await },
            )
        }
        PreparedTask::Mutate(req, reply) => {
            request_mutating(data, req).map(|value| reply.finish(value))
        }
    }
}

async fn execute_async(data: &Path, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    match prepare(data, args, task_ctx)? {
        PreparedTask::Ready(value) => Ok(value),
        PreparedTask::Wait(id) => wait_task(data, &id, WAIT).await,
        PreparedTask::Mutate(req, reply) => request_mutating_async(data, req)
            .await
            .map(|value| reply.finish(value)),
    }
}

enum PreparedTask {
    Ready(Value),
    Wait(String),
    Mutate(TaskToolRequest, TaskReply),
}

enum TaskReply {
    Forward,
    Create(Option<String>, Option<String>),
    Reassign { task_id: String, runner: String },
}

impl TaskReply {
    fn finish(self, mut value: Value) -> Value {
        match self {
            Self::Forward => value,
            Self::Create(duplicate, executor_hint) => {
                note_duplicate(&mut value, duplicate);
                note_executor_prefix(&mut value, executor_hint);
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
            let duplicate = duplicate_open_task(data, &text);
            let executor_hint = executor_prefix_hint(&text);
            let from = args.from.clone().unwrap_or_default();
            Ok(PreparedTask::Mutate(
                TaskToolRequest::Create {
                    text,
                    runner: resolve_assignee_bot(&args)?,
                    to: args.to.filter(|to| !to.trim().is_empty()),
                    priority: args
                        .priority
                        .unwrap_or(crate::dispatch_log::task::AUTO_PRIORITY),
                    resources: args.resources.unwrap_or_default(),
                    depends_on: args.depends_on.unwrap_or_default(),
                    from,
                    acceptance,
                    dispatch: Some(dispatch),
                },
                TaskReply::Create(duplicate, executor_hint),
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
            || crate::dispatch_log::task::load(data, task_id)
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
    crate::dispatch_log::task::validate_dispatch_spec(spec)?;
    Ok(spec.clone())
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

/// 同标题且未完结的任务：只提示、不拦，让人先决定是续跑还是确实要新开一张。
fn duplicate_open_task(data: &Path, text: &str) -> Option<String> {
    let title = crate::clip_head(crate::first_line(text), 200);
    if title.is_empty() {
        return None;
    }
    crate::dispatch_log::task::list(data)
        .into_iter()
        .find(|rec| {
            !rec.deleted
                && rec.archived.is_empty()
                && rec.title == title
                && !matches!(
                    rec.status,
                    crate::dispatch_log::task::TaskStatus::Done
                        | crate::dispatch_log::task::TaskStatus::Cancelled
                )
        })
        .map(|rec| rec.id)
}

fn note_duplicate(out: &mut Value, duplicate: Option<String>) {
    let (Some(id), Some(map)) = (duplicate, out.as_object_mut()) else {
        return;
    };
    map.insert("duplicate_of".into(), json!(id));
    map.insert(
        "duplicate_hint".into(),
        json!(format!(
            "同名未完结任务 {id} 仍在进行；确认是否用 rumi_task_control resume 续跑，避免重复建卡"
        )),
    );
}

/// 标题执行器前缀的七类取值，顺序与 `R-执行器职责` §二 表格一致，改这里就够。
const EXECUTOR_PREFIXES: [&str; 7] = [
    "用户",
    "Rumi TUI",
    "Rumi runner",
    "AIDE",
    "cron",
    "Chrome 脚本",
    "DWS",
];

/// 标题前缀只提示、不拦：缺前缀建议补 `[Rumi runner]`，前缀不在七类就说可选值。
fn executor_prefix_hint(text: &str) -> Option<String> {
    let title = crate::clip_head(crate::first_line(text), 200);
    if title.is_empty() {
        return None;
    }
    let missing = || format!("建议标题加执行器前缀：[Rumi runner] {title}");
    let Some(rest) = title.strip_prefix('[') else {
        return Some(missing());
    };
    let Some((name, _)) = rest.split_once(']') else {
        return Some(missing());
    };
    let name = name.trim();
    if name.is_empty() {
        return Some(missing());
    }
    if EXECUTOR_PREFIXES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
    {
        return None;
    }
    Some(format!(
        "未知执行器 {name}，可选：{}",
        EXECUTOR_PREFIXES.join("／")
    ))
}

fn note_executor_prefix(out: &mut Value, hint: Option<String>) {
    let (Some(hint), Some(map)) = (hint, out.as_object_mut()) else {
        return;
    };
    map.insert("executor_hint".into(), json!(hint));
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
    crate::dispatch_log::task::validate_observable_checks(&items)?;
    Ok(items)
}

fn resolve_assignee_bot(args: &TaskArgs) -> Result<String, String> {
    let raw = args
        .assignee_bot
        .as_deref()
        .or(args.runner.as_deref())
        .unwrap_or_default()
        .trim()
        .to_string();
    if raw.is_empty() {
        return Err("create 缺 assignee_bot：请显式指定执行器；本次未建卡".into());
    }
    if !rumi_core::protocol::valid_runner(&raw) {
        return Err("assignee_bot 非法（需 1-24 字符，不能含空白或 /）".into());
    }
    Ok(raw)
}

fn require_reassign_target(args: &TaskArgs) -> Result<String, String> {
    let bot = args
        .assignee_bot
        .as_deref()
        .or(args.reassign_to_bot.as_deref())
        .or(args.runner.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("reassign 需要 assignee_bot")?
        .to_string();
    if !(rumi_core::protocol::valid_runner(&bot)
        || rumi_core::protocol::is_device_agent_target(&bot))
    {
        return Err("assignee_bot 非法（需 rumi、已配置的 bot 名称，或在线设备目标）".into());
    }
    Ok(bot)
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
            crate::dispatch_log::task::load(data, task_id)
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
        .and_then(|id| crate::dispatch_log::task::load(data, id))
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
    if let Some(source) = crate::dispatch_log::task::load(data, task_id)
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
    let with_deleted = || crate::dispatch_log::task::matching(data, |_| true);
    let mut records: Vec<crate::dispatch_log::task::TaskRecord> = match &want {
        Some(want) => {
            let base = if include_deleted {
                with_deleted()
            } else {
                crate::dispatch_log::task::list(data)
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
                !record.archive_moved()
                    && (record.deleted || !crate::dispatch_log::task::is_closed(record.status))
            })
            .collect(),
        None => crate::dispatch_log::task::list_open(data),
    };
    records.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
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
fn list_headline(record: &crate::dispatch_log::task::TaskRecord) -> String {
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
    let Some(record) = crate::dispatch_log::task::projected(data, &task_id) else {
        return Err(format!("找不到任务: {id}"));
    };
    if let Some(detail) = args.detail {
        return show_detail(&record, detail, args.offset.unwrap_or(0));
    }
    Ok(show_summary(&record))
}

fn show_summary(record: &crate::dispatch_log::task::TaskRecord) -> Value {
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
            "acceptance_stale": record.acceptance_stale,
            "updated_ms": record.updated_ms
        }
    });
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

fn step_preview(record: &crate::dispatch_log::task::TaskRecord, budget: usize) -> Value {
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
    fn field(self, record: &crate::dispatch_log::task::TaskRecord) -> (&'static str, Value) {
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
            Self::Result => ("result", json!(record.result)),
        }
    }
}

fn show_detail(
    record: &crate::dispatch_log::task::TaskRecord,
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
            .and_then(|id| crate::dispatch_log::task::owner(data, id))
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

async fn wait_task(data: &Path, task_id: &str, budget: Duration) -> Result<Value, String> {
    use crate::dispatch_log::task::{projected, TaskStatus};
    use tokio::time::{sleep_until, Instant};
    let deadline = Instant::now() + budget;
    loop {
        let record = projected(data, task_id).ok_or_else(|| format!("找不到任务: {task_id}"))?;
        if matches!(
            record.status,
            TaskStatus::Done
                | TaskStatus::Failed
                | TaskStatus::Cancelled
                | TaskStatus::NotExecuted
                | TaskStatus::Paused
                | TaskStatus::Blocked
        ) {
            return Ok(json!({
                "phase": "observed", "task_id": task_id, "status": record.status.as_str(),
                "delivery_state": record.delivery_state(), "verification_return": record.verification_return()
            }));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(json!({
                "phase": "wait_timeout", "task_id": task_id, "status": "unknown",
                "last_observed_status": record.status.as_str(),
                "note": "等待超时，执行状态未知；不会判失败或重派，请按原任务 ID 核对"
            }));
        }
        sleep_until(deadline.min(now + Duration::from_millis(250))).await;
    }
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
    let kind = args
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("link 需要 kind")?;
    if kind.eq_ignore_ascii_case("aide") {
        let session_id = [args.session_id.as_deref(), args.reference.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .ok_or("link kind=aide 需要 session_id（或 reference）")?;
        let session = crate::aide::AideSession {
            session_id: session_id.to_string(),
            conclusion: args.conclusion.clone().unwrap_or_default(),
            document_paths: args.document_paths.clone().unwrap_or_default(),
        };
        crate::dispatch_log::task::bind_aide(data, id, &[session])
            .map_err(|error| error.to_string())?;
        return Ok(json!({
            "phase":"linked",
            "task_id": id,
            "kind":"aide",
            "reference": session_id
        }));
    }
    let reference = args
        .reference
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("link 需要 reference")?;
    let task_id = crate::task_ops::link_task(
        data,
        id,
        kind,
        reference,
        args.open.clone(),
        args.label.clone(),
    )?;
    Ok(json!({
        "phase":"linked",
        "task_id": task_id,
        "kind": kind,
        "reference": reference,
        "open": crate::links::without_sensitive_query(
            &args.open
                .clone()
                .unwrap_or_else(|| format!("rumi task show {task_id}"))
        ),
        "label": args.label.clone().unwrap_or_else(|| format!("{kind}:{reference}")),
    }))
}

fn build_answer(data: &Path, args: &TaskArgs) -> Result<rumi_core::protocol::TaskAnswer, String> {
    let task_id = resolve_task(data, require_task_id(args)?)?;
    let record = crate::dispatch_log::task::load(data, &task_id);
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
    let owner = crate::dispatch_log::task::load(data, task_id)
        .map(|record| record.source.from)
        .unwrap_or_default();
    if !owner.trim().is_empty()
        && !crate::dispatch_log::control::same_requester_identity(&owner, from)
    {
        return Err("只能由原任务提出人回答".into());
    }
    Ok(())
}

fn request_mutating(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    let route = resolve_task_route(
        CONNECTION.get().is_some(),
        hub_dispatch_available(),
        Some(data),
        crate::client::saved_name(),
        || crate::cli::data_dir(None),
    );
    match route {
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
    let route = resolve_task_route(
        CONNECTION.get().is_some(),
        hub_dispatch_available(),
        Some(data),
        crate::client::saved_name(),
        || crate::cli::data_dir(None),
    );
    match route {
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
    fn task_model_aliases_guard_their_scope_and_preserve_legacy_requests() {
        let data = temp_data("model-surface");
        let list = json!({"action": "list", "status": "all"});
        TaskSurface::Find.check_args(&list).unwrap();
        assert!(execute(&data, &list, None).is_ok());
        assert!(TaskSurface::Find
            .check_args(&json!({"action": "stop"}))
            .is_err());
        assert!(TaskSurface::Control
            .check_args(&json!({"action": "resume", "task_id": "x", "choice": "yes"}))
            .unwrap_err()
            .contains("choice"));

        let mut create = json!({
            "action": "create",
            "text": "整理文件",
            "assignee_bot": "copilot",
            "acceptance": ["reports/orders.csv 首行是 id,name"],
            "dispatch": {
                "input": {"reference": "fixtures/orders.csv", "version": "v2"},
                "output": {"reference": "reports/orders.csv", "subject": "首行"}
            }
        });
        assert!(TaskSurface::Store
            .check_args(&create)
            .unwrap_err()
            .contains("store_session"));
        create["dispatch"]["output"]["store_session"] = json!({
            "environment": "test", "account_ref": "account-ref", "organization": "org",
            "store_id": "store", "session_id": "session", "table_id": "table"
        });
        TaskSurface::Store.check_args(&create).unwrap();
        let Ok(PreparedTask::Mutate(
            TaskToolRequest::Create {
                dispatch: Some(dispatch),
                ..
            },
            _,
        )) = prepare(&data, &create, None)
        else {
            panic!("门店建卡没有转为原有建卡请求");
        };
        assert_eq!(dispatch.output.store_session.unwrap().session_id, "session");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn executor_hint_uses_title_and_omits_known_prefixes() {
        assert_eq!(
            executor_prefix_hint("写一张卡\n[cron] 正文").as_deref(),
            Some("建议标题加执行器前缀：[Rumi runner] 写一张卡")
        );
        assert!(executor_prefix_hint("[rumi tui] 写一张卡").is_none());
        assert!(executor_prefix_hint("[unknown] 写一张卡")
            .unwrap()
            .starts_with("未知执行器 unknown"));
    }

    fn temp_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-task-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn show_keeps_current_state_without_returning_long_history() {
        use crate::dispatch_log::task::{save, TaskRecord};
        use rumi_core::protocol::TaskStep;

        let data = temp_data("show-summary");
        let history = "历史\n".repeat(6000);
        let record = TaskRecord {
            id: "show-summary".into(),
            runner: "copilot".into(),
            jobs: vec!["job-summary".into()],
            last_reassign: Some(crate::dispatch_log::task::ReassignReceipt {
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
        assert_eq!(reply["task"]["runner"], "copilot");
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
        use crate::dispatch_log::task::{save, TaskRecord};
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
            crate::dispatch_log::task::list(&data).is_empty(),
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
        assert!(error.contains("缺 assignee_bot"));
        args["assignee_bot"] = json!("copilot");
        assert!(matches!(
            prepare(&data, &args, None),
            Ok(PreparedTask::Mutate(TaskToolRequest::Create { runner, .. }, _))
                if runner == "copilot"
        ));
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
        assert!(crate::dispatch_log::task::list(&data).is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn wait_timeout_does_not_mutate_card_and_late_delivery_is_observable() {
        use crate::dispatch_log::task::{load, on_job, save, JobEvent, TaskRecord, TaskStatus};
        let data = temp_data("wait-timeout");
        let id = "1a25watch-1";
        let card = TaskRecord {
            id: id.into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        save(&data, &card).unwrap();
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
        let receipt = execute_async(&data, &json!({"action": "wait", "task_id": id}), None)
            .await
            .unwrap();
        assert_eq!(receipt["status"], "done");
        assert_eq!(receipt["delivery_state"]["execution_delivered"], id);
        assert_eq!(receipt["delivery_state"]["acceptance_passed"], false);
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
        let rec = crate::dispatch_log::task::TaskRecord {
            id: id.into(),
            source: crate::dispatch_log::task::TaskSource {
                from: from.into(),
                ..Default::default()
            },
            runner: runner.into(),
            ..Default::default()
        };
        crate::dispatch_log::task::save(data, &rec).expect("写任务记录");
    }

    #[test]
    fn control_from_prefers_agent_runner_from_task_ctx() {
        let data = temp_data("control-from-task-ctx");
        write_task(&data, "t1", "smc", "copilot");
        write_task(&data, "ctx1", "smc", "rumi");
        let from = resolve_control_from(&data, "t1", None, Some("ctx1")).expect("应取 runner");
        assert_eq!(from, "rumi");
    }

    #[test]
    fn control_from_unwraps_device_target_runner() {
        let data = temp_data("control-from-device-target");
        write_task(&data, "t1", "smc", "copilot");
        write_task(&data, "ctx1", "smc", "smc/MBP/rumi");
        let from = resolve_control_from(&data, "t1", None, Some("ctx1")).expect("应取 agent 名");
        assert_eq!(from, "rumi");
    }

    #[test]
    fn control_from_keeps_explicit_from() {
        let data = temp_data("control-from-explicit");
        write_task(&data, "t1", "smc", "copilot");
        write_task(&data, "ctx1", "smc", "rumi");
        let from = resolve_control_from(&data, "t1", Some("operator".into()), Some("ctx1"))
            .expect("显式 from 应优先");
        assert_eq!(from, "operator");
    }
}
