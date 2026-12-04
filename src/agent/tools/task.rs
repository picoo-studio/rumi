//! 任务工具层：复用 `task_ops` 的读取投影与请求编码，不反向依赖 CLI 分发流程。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;

pub struct Task;

const WAIT: Duration = Duration::from_secs(10);
pub(crate) const CREATE_RECEIPT_PREFIX: &str = "RUMI_TASK_CREATED ";

struct Connection {
    host: String,
    port: u16,
    token: String,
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
        /// 建卡即带验收项；空表示由后续 rumi_plan 补。
        acceptance: Vec<String>,
    },
    /// 转交给另一个执行者（仅 action=handoff 使用）。
    Handoff {
        task_id: String,
        text: String,
        from: String,
    },
    /// 改派卡住或排队的任务（仅 action=reassign 使用）。
    Reassign {
        task_id: String,
        runner: String,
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
        from: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Create,
    List,
    Board,
    Show,
    Handoff,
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
            "handoff" => Ok(Self::Handoff),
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
                "未知 action: {other}；可用 action: create/list/board/show/handoff/reassign/\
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
    text: Option<String>,
    #[serde(default)]
    assignee_bot: Option<String>,
    /// 以下三个旧名不在 schema 里下发，只做兼容解析（老调用方仍能用）。
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    handoff_to_bot: Option<String>,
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

impl Tool for Task {
    fn name(&self) -> &'static str {
        "rumi_task"
    }

    fn description(&self) -> &'static str {
        "管理跨会话持久任务：状态、分派与正式验收。start 用于启动计划中、排队、暂停、阻塞或已取消的任务；resume 从首个未完成步骤继续暂停、阻塞、失败或已完成的任务（已取消任务须用 start）；stop 结束任务，cancel 是 stop 的别名。verify 写入带证据的正式验收结论：acceptance_result[].text 必须与任务卡 acceptance 原文逐字一致（仅容忍首尾空白），step 只能填卡片上已有的步骤号；被拒后整条复制原文重发，不改写措辞。运行中的任务须先停止才能 reassign；已完成任务不能 reassign。没有 continue action；正在执行的任务不要对自己 resume/start。在任务里 create 的新任务，提出人记为工作区主人；工作区主人提出的任务，rumi 可以代主人续跑（resume/start/handoff），提出人不变；from 通常省略。"
    }

    fn parameters(&self) -> Value {
        let mut schema = json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["create","list","board","show","handoff","reassign","update","link","answer","pause","stop","delete","resume","start","verify"]},
                "task_id":{"type":"string","description":"Task ID or resolvable id (same behavior as `rumi task show`)"},
                "text":{"type":"string","description":"Task text for create; optional note for handoff; stop 时为结案理由，写进任务卡结果（不传则不改原结果）"},
                "assignee_bot":{"type":"string","description":"Optional assignee for create, and the target for handoff/reassign: rumi or a bot name. Omit to let the hub pick; rumi when nobody is online"},
                "to":{"type":"string","description":"Optional DM target"},
                "priority":{"type":"integer","description":"Optional task priority"},
                "resources":{"type":"array","items":{"type":"string"}},
                "depends_on":{"type":"array","items":{"type":"string"}},
                "limit":{"type":"integer","minimum":1},
                "done_limit":{"type":"integer","minimum":1,"description":"Optional done rows limit for board"},
                "kind":{"type":"string","description":"Link kind for action=link: aide|note|pr 等；note 的 reference 为笔记名"},
                "reference":{"type":"string","description":"Link reference for action=link；kind=aide 时可填 session_id"},
                "open":{"type":"string","description":"Open command/url for action=link"},
                "label":{"type":"string","description":"Link label for action=link"},
                "session_id":{"type":"string","description":"AIDE session ID for action=link with kind=aide（也可放在 reference）"},
                "conclusion":{"type":"string","description":"Optional AIDE session association conclusion"},
                "document_paths":{"type":"array","items":{"type":"string"},"description":"Optional AIDE document paths to associate"},
                "choice":{"type":"string","description":"action=answer 可选"},
                "question_id":{"type":"string","description":"action=answer 可选；默认读取任务待确认问题"},
                "version":{"type":"string","description":"action=answer 可选；默认读取任务待确认版本"},
                "submission_id":{"type":"string","description":"action=answer 可选；默认自动生成"},
                "from":{"type":"string","description":"通常省略：默认取任务提出人。只在代他人操作时填人名，不能填执行者名，不能含 /"},
                "include_deleted":{"type":"boolean","description":"action=list：软删卡（deleted=true）是否一并列出，默认 false；开启后每行多一个 deleted 字段"}
            },
            "required":["action"]
        });
        schema["properties"]["acceptance"] = json!({
            "type":"array",
            "description":"create 时的验收清单，逐条写入卡片 acceptance；verify 会按原文逐字比对，建卡后不可修改（update 不收该字段，要换验收项就另建承接卡）",
            "items":{"type":"string"}
        });
        schema["properties"]["acceptance_result"] = json!({
            "type":"array",
            "description":"Official acceptance conclusions for action=verify; each item needs the agreed text, result, and evidence. An empty list clears previous conclusions.",
            "items":{
                "type":"object","additionalProperties":false,
                "properties":{
                    "text":{"type":"string","description":"Agreed acceptance item text"},
                    "result":{"type":"string","enum":["pass","fail","unverified"]},
                    "evidence":{"type":"string"},
                    "step":{"type":"integer","minimum":1,"description":"Optional matching step number"}
                },
                "required":["text","result","evidence"]
            }
        });
        schema
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let data = crate::data_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::cli::data_dir(None));
        execute(&data, args)
    }
}

pub(crate) async fn call_async(args: &Value) -> Result<Value, String> {
    let data = crate::data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None));
    execute_async(&data, args).await
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    CONNECTION.get_or_init(|| Connection {
        host: host.into(),
        port,
        token: token.into(),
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

pub(crate) fn execute(data: &Path, args: &Value) -> Result<Value, String> {
    let args: TaskArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_task 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    match action {
        Action::List => list_tasks(
            data,
            args.limit,
            args.status.as_deref(),
            args.include_deleted.unwrap_or(false),
        ),
        Action::Board => board_tasks(data, args.done_limit),
        Action::Show => show_task(data, require_task_id(&args)?),
        Action::Create => {
            let text = require_create_text(&args)?;
            let duplicate = duplicate_open_task(data, &text);
            let from = args.from.clone().unwrap_or_default();
            let mut out = request_mutating(
                data,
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
                    acceptance: args.acceptance.clone().unwrap_or_default(),
                },
            )?;
            note_duplicate(&mut out, duplicate);
            Ok(out)
        }
        Action::Handoff => {
            let to_bot = require_handoff_to_bot(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from.clone())?;
            let text = handoff_text(&task_id, &to_bot, args.text.as_deref());
            request_mutating(
                data,
                TaskToolRequest::Handoff {
                    task_id: task_id.clone(),
                    text,
                    from,
                },
            )?;
            Ok(json!({
                "task_id": task_id,
                "phase": "handoff",
                "to_bot": to_bot,
                "note": "已发起 handoff 指令，等待目标 bot 接手"
            }))
        }
        Action::Reassign => {
            let runner = require_reassign_target(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_reassign_from(data, &task_id, args.from.clone())?;
            request_mutating(
                data,
                TaskToolRequest::Reassign {
                    task_id: task_id.clone(),
                    runner: runner.clone(),
                    from,
                },
            )?;
            Ok(json!({
                "task_id": task_id,
                "phase": "reassign",
                "runner": runner,
                "note": "已改派，任务回到排队并在原任务线程里接着跑"
            }))
        }
        Action::Update => {
            require_non_empty_update(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            request_mutating(
                data,
                TaskToolRequest::Update {
                    task_id,
                    priority: args.priority,
                    resources: args.resources,
                    depends_on: args.depends_on,
                    from,
                },
            )
        }
        Action::Link => link_task(data, &args),
        Action::Answer => {
            let answer = build_answer(data, &args)?;
            let from = resolve_from(data, &answer.task_id, args.from)?;
            ensure_answer_owner(data, &answer.task_id, &from)?;
            request_mutating(data, TaskToolRequest::Answer { answer, from })
        }
        Action::Stop
        | Action::Pause
        | Action::Cancel
        | Action::Delete
        | Action::Resume
        | Action::Start => {
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            let action = match action {
                Action::Stop | Action::Cancel => TaskAction::Stop,
                Action::Pause => TaskAction::Pause,
                Action::Delete => TaskAction::Delete,
                Action::Resume => TaskAction::Resume,
                Action::Start => TaskAction::Start,
                _ => unreachable!(),
            };
            request_mutating(
                data,
                TaskToolRequest::Control {
                    task_id,
                    action,
                    text: args.text.clone(),
                    from,
                },
            )
        }
        Action::Verify => {
            // 先校验参数再查任务：缺 acceptance_result 该报参数错，不报"找不到任务"。
            let acceptance_result = require_acceptance_result(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            request_mutating(
                data,
                TaskToolRequest::Verify {
                    task_id,
                    acceptance_result,
                    from,
                },
            )
        }
    }
}

async fn execute_async(data: &Path, args: &Value) -> Result<Value, String> {
    let args: TaskArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_task 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    match action {
        Action::List => list_tasks(
            data,
            args.limit,
            args.status.as_deref(),
            args.include_deleted.unwrap_or(false),
        ),
        Action::Board => board_tasks(data, args.done_limit),
        Action::Show => show_task(data, require_task_id(&args)?),
        Action::Create => {
            let text = require_create_text(&args)?;
            let duplicate = duplicate_open_task(data, &text);
            let from = args.from.clone().unwrap_or_default();
            let mut out = request_mutating_async(
                data,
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
                    acceptance: args.acceptance.clone().unwrap_or_default(),
                },
            )
            .await?;
            note_duplicate(&mut out, duplicate);
            Ok(out)
        }
        Action::Handoff => {
            let to_bot = require_handoff_to_bot(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from.clone())?;
            let text = handoff_text(&task_id, &to_bot, args.text.as_deref());
            request_mutating_async(
                data,
                TaskToolRequest::Handoff {
                    task_id: task_id.clone(),
                    text,
                    from,
                },
            )
            .await?;
            Ok(json!({
                "task_id": task_id,
                "phase": "handoff",
                "to_bot": to_bot,
                "note": "已发起 handoff 指令，等待目标 bot 接手"
            }))
        }
        Action::Reassign => {
            let runner = require_reassign_target(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_reassign_from(data, &task_id, args.from.clone())?;
            request_mutating_async(
                data,
                TaskToolRequest::Reassign {
                    task_id: task_id.clone(),
                    runner: runner.clone(),
                    from,
                },
            )
            .await?;
            Ok(json!({
                "task_id": task_id,
                "phase": "reassign",
                "runner": runner,
                "note": "已改派，任务回到排队并在原任务线程里接着跑"
            }))
        }
        Action::Update => {
            require_non_empty_update(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            request_mutating_async(
                data,
                TaskToolRequest::Update {
                    task_id,
                    priority: args.priority,
                    resources: args.resources,
                    depends_on: args.depends_on,
                    from,
                },
            )
            .await
        }
        Action::Link => link_task(data, &args),
        Action::Answer => {
            let answer = build_answer(data, &args)?;
            let from = resolve_from(data, &answer.task_id, args.from)?;
            ensure_answer_owner(data, &answer.task_id, &from)?;
            request_mutating_async(data, TaskToolRequest::Answer { answer, from }).await
        }
        Action::Stop
        | Action::Pause
        | Action::Cancel
        | Action::Delete
        | Action::Resume
        | Action::Start => {
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            let action = match action {
                Action::Stop | Action::Cancel => TaskAction::Stop,
                Action::Pause => TaskAction::Pause,
                Action::Delete => TaskAction::Delete,
                Action::Resume => TaskAction::Resume,
                Action::Start => TaskAction::Start,
                _ => unreachable!(),
            };
            request_mutating_async(
                data,
                TaskToolRequest::Control {
                    task_id,
                    action,
                    text: args.text.clone(),
                    from,
                },
            )
            .await
        }
        Action::Verify => {
            // 先校验参数再查任务：缺 acceptance_result 该报参数错，不报"找不到任务"。
            let acceptance_result = require_acceptance_result(&args)?;
            let task_id = resolve_task(data, require_task_id(&args)?)?;
            let from = resolve_from(data, &task_id, args.from)?;
            request_mutating_async(
                data,
                TaskToolRequest::Verify {
                    task_id,
                    acceptance_result,
                    from,
                },
            )
            .await
        }
    }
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
            "同名未完结任务 {id} 仍在进行；先确认它是否需要 resume，避免重复建卡"
        )),
    );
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

fn resolve_assignee_bot(args: &TaskArgs) -> Result<String, String> {
    let raw = args
        .assignee_bot
        .as_deref()
        .or(args.runner.as_deref())
        .unwrap_or_default()
        .trim()
        .to_string();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if !rumi_core::protocol::valid_runner(&raw) {
        return Err("assignee_bot 非法（需 1-24 字符，不能含空白或 /）".into());
    }
    Ok(raw)
}

fn require_handoff_to_bot(args: &TaskArgs) -> Result<String, String> {
    let bot = args
        .assignee_bot
        .as_deref()
        .or(args.handoff_to_bot.as_deref())
        .or(args.runner.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("handoff 需要 assignee_bot")?
        .to_string();
    if !rumi_core::protocol::valid_runner(&bot) {
        return Err("assignee_bot 非法（需 1-24 字符，不能含空白或 /）".into());
    }
    Ok(bot)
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

const HANDOFF_MARK: &str = "请接手任务 ";

fn handoff_text(task_id: &str, to_bot: &str, note: Option<&str>) -> String {
    let tail = note.map(str::trim).unwrap_or_default();
    if tail.is_empty() {
        format!("@{to_bot} {HANDOFF_MARK}{task_id}")
    } else {
        format!("@{to_bot} {HANDOFF_MARK}{task_id}：{tail}")
    }
}

/// Target named by a `handoff_text` line, so the hub can check it before continuing.
pub(crate) fn handoff_target(text: &str) -> Option<&str> {
    let (head, rest) = text.trim_start().strip_prefix('@')?.split_once(' ')?;
    rest.starts_with(HANDOFF_MARK).then_some(head)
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

fn show_task(data: &Path, id: &str) -> Result<Value, String> {
    let task_id = resolve_task(data, id)?;
    let Some(record) = crate::dispatch_log::task::projected(data, &task_id) else {
        return Err(format!("找不到任务: {id}"));
    };
    Ok(json!({
        "phase":"shown",
        "task_id": task_id,
        "status": record.status.as_str(),
        "task": {
            "id": record.id,
            "title": record.title,
            "goal": record.goal,
            "status": record.status.as_str(),
            "cursor": record.cursor,
            // 背景索引：只给 links，不给 events（events 只在 TUI 里看）。
            "links": crate::task_ops::links_note_first(&record),
            "steps": record.steps,
            // 验收项要能读：门禁靠它，投影漏了会让「无验收项」与「有验收项」在读数上分不开。
            "acceptance": record.acceptance,
            "acceptance_result": record.acceptance_result,
            "acceptance_stale": record.acceptance_stale,
            "result": record.result,
            "updated_ms": record.updated_ms
        }
    }))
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
            "update 至少需要 priority/resources/depends_on 之一（可用空数组清空）".to_string(),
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
        "open": crate::task_ops::sanitize_open(
            args.open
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
            request(connection, req)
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
            request_async(connection, req).await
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
            | TaskToolRequest::Handoff { from, .. }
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
    let connection = resolve_connection(data)?;
    request(&connection, req)
}

async fn request_from_data_async(data: &Path, req: TaskToolRequest) -> Result<Value, String> {
    let connection = resolve_connection(data)?;
    request_async(&connection, req).await
}

fn resolve_connection(data: &Path) -> Result<Connection, String> {
    let hub = crate::client::device::load_preferred_hub(data)?;
    let mut host = hub.host.and_then(|host| normalize_host(&host));
    let mut port = hub.port;
    let mut token = normalize_token(hub.token);
    if host.is_none() {
        if let Some((local_host, local_port)) = local_hub_address(data) {
            host = Some(local_host);
            port = Some(local_port);
        }
    }
    if token.is_none() {
        token = local_hub_token(data);
    }
    let host = host.ok_or(
        "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），rumi_task 不可用",
    )?;
    Ok(Connection {
        host,
        port: port.unwrap_or(8787),
        token: token.unwrap_or_default(),
        owner: Mutex::new(String::new()),
    })
}

fn local_hub_address(data: &Path) -> Option<(String, u16)> {
    let launch = crate::cli::read_hub_meta(data)?.launch?;
    let host = normalize_host(&launch.host)?;
    Some((host, launch.port))
}

fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let parsed = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
    if parsed.is_some_and(|ip| ip.is_unspecified()) {
        return Some("127.0.0.1".into());
    }
    Some(host)
}

fn normalize_token(token: Option<String>) -> Option<String> {
    let token = token?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn local_hub_token(data: &Path) -> Option<String> {
    let path = data.join("hub.token");
    let bytes = std::fs::read(path).ok()?;
    let token = String::from_utf8(bytes).ok()?;
    normalize_token(Some(token))
}

fn hub_dispatch_available() -> bool {
    HUB_DISPATCH.lock().unwrap().is_some()
}

fn request(connection: &Connection, req: TaskToolRequest) -> Result<Value, String> {
    let host = connection.host.clone();
    let port = connection.port;
    let token = connection.token.clone();
    super::run_async_in_new_thread(
        "rumi_task 运行时创建失败",
        "rumi_task 线程异常退出",
        move || request_inner(host, port, token, req),
    )
}

async fn request_async(connection: &Connection, req: TaskToolRequest) -> Result<Value, String> {
    request_inner(
        connection.host.clone(),
        connection.port,
        connection.token.clone(),
        req,
    )
    .await
}

async fn request_inner(
    host: String,
    port: u16,
    token: String,
    req: TaskToolRequest,
) -> Result<Value, String> {
    tokio::time::timeout(WAIT, async {
        let mut client = Client::connect_silent(&host, port, &token)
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
    .map_err(|_| "rumi_task 操作超时，结果未知；请先核对任务记录".to_string())?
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
            ..
        } => {
            client
                .send(ClientMsg::Task {
                    text,
                    runner,
                    to,
                    priority,
                    resources,
                    depends_on,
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
        TaskToolRequest::Handoff {
            task_id,
            text,
            from,
        } => {
            client
                .send(crate::task_ops::continue_message(&task_id, &from, &text))
                .await
                .map_err(|error| format!("转交写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "handoff").await
        }
        TaskToolRequest::Reassign {
            task_id,
            runner,
            from,
        } => {
            client
                .send(ClientMsg::TaskReassign {
                    id: task_id.clone(),
                    runner,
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
        TaskToolRequest::Verify {
            task_id,
            acceptance_result,
            from,
        } => {
            client
                .send(ClientMsg::TaskVerify {
                    id: task_id.clone(),
                    acceptance_result,
                    from: Some(from),
                })
                .await
                .map_err(|error| format!("验收结论写出失败：{error}"))?;
            wait_simple_sys(client, &task_id, "verify").await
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
    use crate::dispatch_log::task::{self, StepStatus, TaskRecord, TaskStatus};
    use rumi_core::protocol::TaskAction;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    fn dispatch_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn sample_args(action: &str) -> Value {
        json!({ "action": action })
    }

    #[test]
    fn list_defaults_to_open_tasks_with_light_fields() {
        let data = crate::test_util::scratch();
        for (id, status) in [
            ("fiction-live", TaskStatus::Running),
            ("fiction-done", TaskStatus::Done),
            ("fiction-cancelled", TaskStatus::Cancelled),
        ] {
            let mut rec = TaskRecord {
                id: id.into(),
                title: format!("{id} 标题"),
                result: "虚构结果正文".into(),
                ..Default::default()
            };
            rec.status = status;
            rec.archived = if id == "fiction-cancelled" {
                "log/archive/fiction".into()
            } else {
                String::new()
            };
            task::save(&data, &rec).unwrap();
        }
        let listed = list_tasks(&data, None, None, false).unwrap();
        let rows = listed["tasks"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["id"], "fiction-live");
        // 行内不再带详情字段。
        assert!(rows[0].get("steps").is_none());
        assert!(rows[0].get("result").is_none());
        assert!(rows[0].get("goal").is_none());
        assert!(rows[0].get("headline").is_some());
        // 显式给 status 才查历史：自动收口的完成卡仍查得到，只有搬进归档目录的查不到。
        assert_eq!(
            task::load(&data, "fiction-done").unwrap().archived,
            task::AUTO_ARCHIVED
        );
        let done = list_tasks(&data, None, Some("done"), false).unwrap();
        let done_rows = done["tasks"].as_array().unwrap();
        assert_eq!(done_rows.len(), 1, "{done}");
        assert_eq!(done_rows[0]["id"], "fiction-done");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 软删卡：默认看不见；include_deleted 能看见且带原 status。
    #[test]
    fn list_include_deleted_shows_soft_deleted_cards_with_original_status() {
        let data = crate::test_util::scratch();
        for (id, status, deleted) in [
            ("fiction-live", TaskStatus::Running, false),
            ("fiction-deleted-paused", TaskStatus::Paused, true),
            ("fiction-deleted-planned", TaskStatus::Planned, true),
        ] {
            let mut rec = TaskRecord {
                id: id.into(),
                title: format!("{id} 标题"),
                deleted,
                ..Default::default()
            };
            rec.status = status;
            task::save(&data, &rec).unwrap();
        }
        // 默认输出与改动前一致：只有活跃卡，且不带 deleted 字段。
        let plain = list_tasks(&data, None, None, false).unwrap();
        let plain_rows = plain["tasks"].as_array().unwrap();
        assert_eq!(plain_rows.len(), 1, "{plain}");
        assert_eq!(plain_rows[0]["id"], "fiction-live");
        assert!(plain_rows[0].get("deleted").is_none(), "{plain}");

        let all = list_tasks(&data, None, None, true).unwrap();
        let rows = all["tasks"].as_array().unwrap();
        let row = |id: &str| {
            rows.iter()
                .find(|row| row["id"] == id)
                .unwrap_or_else(|| panic!("缺 {id}：{all}"))
        };
        assert_eq!(rows.len(), 3, "{all}");
        assert_eq!(row("fiction-deleted-paused")["status"], "paused");
        assert_eq!(row("fiction-deleted-paused")["deleted"], true);
        assert_eq!(row("fiction-deleted-planned")["status"], "planned");
        assert_eq!(row("fiction-live")["deleted"], false);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 软删卡的 source.from 是空串：不能先撞「from 非法」。
    #[test]
    fn resolve_from_skips_empty_record_source() {
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fiction-deleted".into(),
                deleted: true,
                ..Default::default()
            },
        )
        .unwrap();
        match resolve_from(&data, "fiction-deleted", None) {
            Ok(from) => assert!(!from.trim().is_empty(), "取到的 from 不能是空串"),
            Err(error) => {
                assert!(
                    !error.contains("from 非法"),
                    "空串 source.from 不该撞 from 校验：{error}"
                );
                assert!(error.contains("缺少 from"), "{error}");
            }
        }
        assert_eq!(
            resolve_from(&data, "fiction-deleted", Some("alice".into())).unwrap(),
            "alice"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn duplicate_open_task_hints_only_live_cards() {
        let data = crate::test_util::scratch();
        let mut rec = TaskRecord {
            id: "fictional-live".into(),
            title: "虚构任务".into(),
            ..Default::default()
        };
        rec.status = TaskStatus::Running;
        task::save(&data, &rec).unwrap();
        assert_eq!(
            duplicate_open_task(&data, "虚构任务\n补充细节").as_deref(),
            Some("fictional-live")
        );
        // 已完结的不提示。
        rec.status = TaskStatus::Done;
        task::save(&data, &rec).unwrap();
        assert!(duplicate_open_task(&data, "虚构任务").is_none());
        // 文本首行为空时仍按首个非空行比对，不再退化成空标题。
        rec.status = TaskStatus::Queued;
        task::save(&data, &rec).unwrap();
        assert_eq!(
            duplicate_open_task(&data, "\n\n虚构任务").as_deref(),
            Some("fictional-live")
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn validates_required_fields_and_actions() {
        let data = crate::test_util::scratch();
        for (args, expect) in [
            (json!({}), "missing field `action`"),
            (sample_args("fictional-action"), "未知 action"),
            (json!({"action":"create"}), "create 需要非空 text"),
            (
                json!({"action":"create","text":"   "}),
                "create 需要非空 text",
            ),
            (
                json!({"action":"update","task_id":"fictional-task"}),
                "update 至少需要",
            ),
            (json!({"action":"show"}), "task_id 不能为空"),
            (json!({"action":"stop"}), "task_id 不能为空"),
            (
                json!({"action":"continue","task_id":"fictional-task","text":"补充"}),
                "未知 action",
            ),
            (
                json!({"action":"send","task_id":"fictional-task","text":"补充"}),
                "未知 action",
            ),
            (
                json!({"action":"verify","task_id":"fictional-task"}),
                "verify 需要 acceptance_result",
            ),
            (
                json!({"action":"handoff","task_id":"fictional-task"}),
                "handoff 需要 assignee_bot",
            ),
            (
                json!({"action":"answer","task_id":"fictional-task"}),
                "找不到任务",
            ),
            (
                json!({"action":"file","task_id":"fictional-task"}),
                "未知 action",
            ),
            (
                json!({"action":"continue","task_id":"fictional-task","text":"补充"}),
                "可用 action",
            ),
        ] {
            let error = execute(&data, &args).unwrap_err();
            assert!(error.contains(expect), "expect `{expect}`, got `{error}`");
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn show_links_note_first_without_events() {
        let data = crate::test_util::scratch();
        let mut record = TaskRecord {
            id: "fictional-links".into(),
            title: "fictional links".into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        record
            .external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "pr".into(),
                r#ref: "42".into(),
                open: "https://fictional.example/pull/42".into(),
                label: "PR-42".into(),
            });
        record
            .external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "note".into(),
                r#ref: "Fictional Background".into(),
                open: String::new(),
                label: "背景笔记".into(),
            });
        record.events.push(rumi_core::protocol::TaskStep {
            n: 1,
            title: "fictional event".into(),
            status: StepStatus::Running,
            summary: "fictional event body".into(),
            ..Default::default()
        });
        task::save(&data, &record).unwrap();

        let shown = execute(&data, &json!({"action":"show","task_id":"fictional-links"})).unwrap();
        let links = shown["task"]["links"].as_array().unwrap();
        assert_eq!(links.len(), 2, "{shown}");
        assert_eq!(links[0]["kind"], "note", "{shown}");
        assert_eq!(links[0]["ref"], "Fictional Background");
        assert_eq!(links[1]["kind"], "pr", "{shown}");
        // events 只给 TUI 看：show 里连字段都不出现。
        let text = shown.to_string();
        assert!(!text.contains("\"events\""), "{shown}");
        assert!(!text.contains("fictional event"), "{shown}");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn list_and_show_read_saved_task_records() {
        let data = crate::test_util::scratch();
        let mut record = TaskRecord {
            id: "fictional-task".into(),
            title: "fictional title".into(),
            goal: "fictional goal".into(),
            status: TaskStatus::Running,
            result: "fictional result".into(),
            ..Default::default()
        };
        record.steps.push(rumi_core::protocol::TaskStep {
            n: 1,
            title: "fictional step".into(),
            status: StepStatus::Running,
            ..Default::default()
        });
        record.cursor = 1;
        task::save(&data, &record).unwrap();

        let listed = execute(&data, &json!({"action":"list","limit":1})).unwrap();
        assert_eq!(listed["tasks"][0]["id"], "fictional-task");
        assert_eq!(listed["tasks"][0]["status"], "running");

        let shown = execute(&data, &json!({"action":"show","task_id":"fictional-task"})).unwrap();
        assert_eq!(shown["task"]["id"], "fictional-task");
        assert_eq!(shown["task"]["steps"][0]["title"], "fictional step");
        assert_eq!(shown["task"]["result"], "fictional result");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn create_and_control_route_to_dispatch_with_real_task_id() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        let create_count = Arc::new(AtomicUsize::new(0));
        let control_count = Arc::new(AtomicUsize::new(0));
        let create_count_c = Arc::clone(&create_count);
        let control_count_c = Arc::clone(&control_count);
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Create { text, .. } => {
                create_count_c.fetch_add(1, Ordering::SeqCst);
                assert_eq!(text, "fictional task");
                Ok(json!({
                    "task_id":"fictional-task",
                    "phase":"created",
                    "status":"queued",
                    "note":"已创建后台任务并开始排队/执行，尚未完成"
                }))
            }
            TaskToolRequest::Control {
                task_id,
                action,
                text,
                from,
            } => {
                control_count_c.fetch_add(1, Ordering::SeqCst);
                assert_eq!(task_id, "fictional-task");
                assert_eq!(from, "fiction-asker");
                assert!(text.is_none(), "这通测试没带结案理由");
                assert!(matches!(action, TaskAction::Pause | TaskAction::Stop));
                Ok(json!({
                    "task_id":"fictional-task",
                    "phase": match action {
                        TaskAction::Pause => "pause",
                        TaskAction::Stop => "stop",
                        TaskAction::Resume => "resume",
                        TaskAction::Start => "start",
                        TaskAction::Delete => "delete",
                    }
                }))
            }
            TaskToolRequest::Handoff { .. } => unreachable!(),
            TaskToolRequest::Answer { .. } => unreachable!(),
            TaskToolRequest::Update { .. } => unreachable!(),
            TaskToolRequest::Verify { .. } => unreachable!(),
            TaskToolRequest::Reassign { .. } => unreachable!(),
        }));
        let created = execute(
            &data,
            &json!({"action":"create","text":"fictional task","from":"fiction-asker"}),
        )
        .unwrap();
        assert_eq!(created["task_id"], "fictional-task");
        assert!(created["note"].as_str().unwrap().contains("尚未完成"));
        assert_eq!(create_count.load(Ordering::SeqCst), 1);

        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                source: task::TaskSource {
                    from: "fiction-asker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let _ = execute(&data, &json!({"action":"pause","task_id":"fictional-task"})).unwrap();
        let _ = execute(
            &data,
            &json!({"action":"cancel","task_id":"fictional-task"}),
        )
        .unwrap();
        assert_eq!(control_count.load(Ordering::SeqCst), 2);
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn schema_declares_acceptance_and_create_passes_it_through() {
        let _guard = dispatch_lock();
        let schema = Task.parameters();
        assert_eq!(schema["properties"]["acceptance"]["type"], "array");
        assert!(schema["properties"]["acceptance"]["description"]
            .as_str()
            .unwrap()
            .contains("建卡后不可修改"));
        let data = crate::test_util::scratch();
        install_hub_dispatch(Arc::new(|request| match request {
            TaskToolRequest::Create { acceptance, .. } => {
                assert_eq!(acceptance, vec!["a".to_string(), "b".to_string()]);
                Ok(json!({"task_id":"fictional-task","phase":"created"}))
            }
            _ => unreachable!(),
        }));
        let created = execute(
            &data,
            &json!({"action":"create","text":"fictional task","acceptance":["a","b"]}),
        )
        .unwrap();
        assert_eq!(created["phase"], "created");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn create_prefers_assignee_bot_over_runner_alias() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Create { runner, .. } => {
                assert_eq!(runner, "buffet");
                Ok(json!({
                    "task_id":"fictional-task",
                    "phase":"created",
                    "status":"queued"
                }))
            }
            _ => unreachable!(),
        }));
        let created = execute(
            &data,
            &json!({
                "action":"create",
                "text":"fictional task",
                "assignee_bot":"buffet",
                "runner":"legacy-runner"
            }),
        )
        .unwrap();
        assert_eq!(created["phase"], "created");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn handoff_routes_with_bot_mention() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                source: task::TaskSource {
                    from: "fiction-asker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Handoff {
                task_id,
                text,
                from,
            } => {
                assert_eq!(task_id, "fictional-task");
                assert_eq!(from, "fiction-asker");
                assert!(text.contains("@buffet"));
                assert!(text.contains("接手任务"));
                Ok(json!({"task_id":"fictional-task","phase":"handoff"}))
            }
            _ => unreachable!(),
        }));
        let handed = execute(
            &data,
            &json!({
                "action":"handoff",
                "task_id":"fictional-task",
                "handoff_to_bot":"buffet",
                "text":"请优先处理税费链路"
            }),
        )
        .unwrap();
        assert_eq!(handed["phase"], "handoff");
        assert_eq!(handed["to_bot"], "buffet");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn board_groups_rows_by_status_and_confirmation() {
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fiction-ask".into(),
                title: "need answer".into(),
                status: TaskStatus::Blocked,
                confirmation: Some(rumi_core::protocol::TaskConfirmation {
                    withdrawn: false,
                    step: 1,
                    question: Default::default(),
                    answer: None,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        task::save(
            &data,
            &TaskRecord {
                id: "fiction-running".into(),
                title: "running".into(),
                status: TaskStatus::Running,
                ..Default::default()
            },
        )
        .unwrap();
        task::save(
            &data,
            &TaskRecord {
                id: "fiction-done-a".into(),
                title: "done a".into(),
                status: TaskStatus::Done,
                ..Default::default()
            },
        )
        .unwrap();
        task::save(
            &data,
            &TaskRecord {
                id: "fiction-done-b".into(),
                title: "done b".into(),
                status: TaskStatus::Done,
                ..Default::default()
            },
        )
        .unwrap();
        let value = execute(&data, &json!({"action":"board","done_limit":1})).unwrap();
        assert_eq!(value["phase"], "board");
        assert_eq!(value["board"]["need_answer"][0]["id"], "fiction-ask");
        assert_eq!(value["board"]["running"][0]["id"], "fiction-running");
        assert_eq!(value["board"]["done"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn delete_routes_to_task_control_delete() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                source: task::TaskSource {
                    from: "fiction-asker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Control {
                task_id,
                action,
                text: _,
                from,
            } => {
                assert_eq!(task_id, "fictional-task");
                assert_eq!(from, "fiction-asker");
                assert!(matches!(action, TaskAction::Delete));
                Ok(json!({"task_id":"fictional-task","phase":"delete"}))
            }
            _ => unreachable!(),
        }));
        let deleted = execute(
            &data,
            &json!({"action":"delete","task_id":"fictional-task"}),
        )
        .unwrap();
        assert_eq!(deleted["phase"], "delete");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn update_routes_to_dispatch_and_rejects_empty_payload() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                source: task::TaskSource {
                    from: "fiction-asker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Update {
                task_id,
                priority,
                resources,
                depends_on,
                from,
            } => {
                assert_eq!(task_id, "fictional-task");
                assert_eq!(from, "fiction-asker");
                assert_eq!(priority, Some(2));
                assert_eq!(resources, Some(vec!["db".into()]));
                assert_eq!(depends_on, Some(vec!["task-1".into()]));
                Ok(json!({"task_id":"fictional-task","phase":"update"}))
            }
            _ => unreachable!(),
        }));
        let updated = execute(
            &data,
            &json!({
                "action":"update",
                "task_id":"fictional-task",
                "priority":2,
                "resources":["db"],
                "depends_on":["task-1"]
            }),
        )
        .unwrap();
        assert_eq!(updated["phase"], "update");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn link_persists_external_link() {
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let linked = execute(
            &data,
            &json!({
                "action":"link",
                "task_id":"fictional-task",
                "kind":"pr",
                "reference":"42",
                "open":"https://github.com/example/repo/pull/42?token=secret",
                "label":"PR-42"
            }),
        )
        .unwrap();
        assert_eq!(linked["phase"], "linked");
        assert_eq!(linked["open"], "https://github.com/example/repo/pull/42");
        let saved = task::load(&data, "fictional-task").unwrap();
        assert_eq!(saved.external_links.len(), 1);
        assert_eq!(saved.external_links[0].label, "PR-42");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn answer_routes_to_dispatch_with_confirmation_context() {
        let _guard = dispatch_lock();
        let data = crate::test_util::scratch();
        task::save(
            &data,
            &TaskRecord {
                id: "fictional-task".into(),
                source: task::TaskSource {
                    from: "fiction-asker".into(),
                    ..Default::default()
                },
                confirmation: Some(rumi_core::protocol::TaskConfirmation {
                    withdrawn: false,
                    step: 1,
                    question: rumi_core::protocol::TaskQuestion {
                        id: "q-1".into(),
                        version: "v-1".into(),
                        ..Default::default()
                    },
                    answer: None,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        install_hub_dispatch(Arc::new(move |request| match request {
            TaskToolRequest::Answer { answer, from } => {
                assert_eq!(answer.task_id, "fictional-task");
                assert_eq!(answer.question_id, "q-1");
                assert_eq!(answer.version, "v-1");
                assert_eq!(answer.choice.as_deref(), Some("go"));
                assert_eq!(answer.text, "ack");
                assert_eq!(from, "fiction-asker");
                Ok(json!({
                    "phase":"answered",
                    "task_id":"fictional-task",
                    "question_id":"q-1",
                    "submission_id":answer.submission_id,
                    "accepted":true
                }))
            }
            _ => unreachable!(),
        }));
        let answered = execute(
            &data,
            &json!({
                "action":"answer",
                "task_id":"fictional-task",
                "choice":"go",
                "text":"ack"
            }),
        )
        .unwrap();
        assert_eq!(answered["phase"], "answered");
        clear_hub_dispatch();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_does_not_panic_inside_multi_thread_runtime_worker() {
        let result = tokio::task::spawn(async move {
            request(
                &Connection {
                    host: "fictional-host".into(),
                    port: 8787,
                    token: "fictional-token".into(),
                    owner: Mutex::new("fictional-owner".into()),
                },
                TaskToolRequest::Create {
                    text: "fictional-task".into(),
                    runner: String::new(),
                    to: None,
                    priority: crate::dispatch_log::task::AUTO_PRIORITY,
                    resources: Vec::new(),
                    depends_on: Vec::new(),
                    from: "fictional-owner".into(),
                    acceptance: Vec::new(),
                },
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_does_not_panic_inside_current_thread_runtime_worker() {
        let result = tokio::task::spawn(async move {
            request(
                &Connection {
                    host: "fictional-host".into(),
                    port: 8787,
                    token: "fictional-token".into(),
                    owner: Mutex::new("fictional-owner".into()),
                },
                TaskToolRequest::Create {
                    text: "fictional-task".into(),
                    runner: String::new(),
                    to: None,
                    priority: crate::dispatch_log::task::AUTO_PRIORITY,
                    resources: Vec::new(),
                    depends_on: Vec::new(),
                    from: "fictional-owner".into(),
                    acceptance: Vec::new(),
                },
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }
}
