//! `rumi_cron`：对话里管理定时任务（查、建改、启停、删除、运行/试跑）。
//!
//! 调度权威仍在 Hub：本工具只是入口，写操作经 Hub 鉴权（`may_manage_cron`：发起人或
//! 工作区主人）落盘，不绕过归属检查，也不自建调度状态。定义编辑复用集成层
//! `cron::edit`，与人工通道 `rumi channel cron` 同一套合并/校验逻辑。
//! 连上 Hub 后读写都以 Hub 为准；Hub 在本进程时走锁内本地派发，
//! 否则按当前连接的 Hub 地址 RPC（配置缺失时才回落本地默认实现）。

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, CronAction, ServerMsg};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::client::device::rpc_target;
use crate::integrations::cron::edit;
use crate::prompts::tools::cron as prompt;

pub struct Cron;

const WAIT: Duration = Duration::from_secs(10);

pub(crate) type HubDispatch = Arc<dyn Fn(CronToolRequest) -> Result<Value, String> + Send + Sync>;
static HUB_DISPATCH: Mutex<Option<HubDispatch>> = Mutex::new(None);

/// 交给 Hub 的写请求。
pub(crate) enum CronToolRequest {
    /// 新建或整份覆盖（create，以及 TCP 回落时本地合并好的 update）。
    Put { def: String, from: Option<String> },
    /// 增量更新；Hub 本地时在锁内合并，避免读改写竞争。
    Patch {
        id: String,
        patch: Value,
        from: Option<String>,
    },
    Control {
        id: String,
        action: CronAction,
        from: Option<String>,
    },
}

pub(crate) fn install_hub_dispatch(dispatch: HubDispatch) {
    *HUB_DISPATCH.lock().unwrap() = Some(dispatch);
}

pub(crate) fn clear_hub_dispatch() {
    HUB_DISPATCH.lock().unwrap().take();
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    super::hub_link::configure(host, port, token);
}

fn hub_dispatch() -> Option<HubDispatch> {
    HUB_DISPATCH.lock().unwrap().clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    List,
    Show,
    Create,
    Update,
    Run,
    Dry,
    Pause,
    Resume,
    Delete,
}

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "list" => Ok(Self::List),
            "show" => Ok(Self::Show),
            "create" => Ok(Self::Create),
            "update" => Ok(Self::Update),
            "run" => Ok(Self::Run),
            "dry" => Ok(Self::Dry),
            "pause" => Ok(Self::Pause),
            "resume" => Ok(Self::Resume),
            "delete" => Ok(Self::Delete),
            other => Err(format!("未知 action: {other}")),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    def: Option<Value>,
    #[serde(default)]
    patch: Option<Value>,
}

impl Cron {
    pub(crate) fn description() -> String {
        prompt::DESCRIPTION.into()
    }

    pub(crate) fn parameters() -> Value {
        json!({
            "type":"object","additionalProperties":false,"required":["action"],
            "properties":{
                "action":{"type":"string","enum":["list","show","create","update","run","dry","pause","resume","delete"],"description":prompt::ACTION},
                "id":{"type":"string","description":prompt::ID},
                "from":{"type":"string","description":prompt::FROM},
                "def":{"type":"object","description":prompt::DEF},
                "patch":{"type":"object","description":prompt::PATCH}
            }
        })
    }
}

pub(crate) async fn call_async(args: Value) -> Result<Value, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("rumi_cron 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    let data = crate::data_dir_or_default();
    let from = resolve_from(args.from)?;
    match action {
        Action::List | Action::Show => {
            let action = args.action.clone();
            let read_args = json!({ "id": args.id });
            read_cron(&data, &action, &read_args).await
        }
        Action::Create => {
            let def = edit::parse_def(args.def.ok_or("create 需要 def")?)?;
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            mutate(&data, CronToolRequest::Put { def: text, from }).await
        }
        Action::Update => {
            let id = edit::require_id(args.id.as_deref())?.to_string();
            let patch = args.patch.ok_or("update 需要 patch")?;
            if hub_dispatch().is_some() {
                return mutate(&data, CronToolRequest::Patch { id, patch, from }).await;
            }
            if super::hub_link::current().is_some() {
                return request_patch(&id, patch, from).await;
            }
            mutate(&data, CronToolRequest::Patch { id, patch, from }).await
        }
        Action::Run | Action::Dry | Action::Pause | Action::Resume | Action::Delete => {
            let id = edit::require_id(args.id.as_deref())?.to_string();
            let action = match action {
                Action::Run => CronAction::Run,
                Action::Dry => CronAction::Dry,
                Action::Pause => CronAction::Pause,
                Action::Resume => CronAction::Resume,
                Action::Delete => CronAction::Delete,
                _ => unreachable!(),
            };
            mutate(&data, CronToolRequest::Control { id, action, from }).await
        }
    }
}

pub(crate) fn read_local(data: &Path, action: &str, args: &Value) -> Result<Value, String> {
    let log = data.join("log");
    match action.trim().to_ascii_lowercase().as_str() {
        "list" => edit::list(&log),
        "show" => {
            let id = edit::require_id(args.get("id").and_then(Value::as_str))?;
            edit::show(&log, id)
        }
        other => Err(format!("未知 rumi_cron 读操作：{other}")),
    }
}

async fn read_cron(data: &Path, action: &str, args: &Value) -> Result<Value, String> {
    if hub_dispatch().is_some() || super::hub_link::current().is_none() {
        let data = data.to_path_buf();
        let action = action.to_string();
        let args = args.clone();
        return tokio::task::spawn_blocking(move || read_local(&data, &action, &args))
            .await
            .map_err(|error| format!("rumi_cron 读取任务失败：{error}"))?;
    }
    let id = rumi_core::protocol::nid();
    let connection = super::hub_link::current().ok_or("rumi_cron 不可用")?;
    connect_and_wait(
        connection,
        ClientMsg::CronRead {
            id: id.clone(),
            action: action.to_string(),
            args: args.clone(),
        },
        |msg| match msg {
            ServerMsg::CronReadResult {
                id: rid,
                result,
                error,
            } if rid == &id => Some(match error {
                Some(message) => Err(message.clone()),
                None => Ok(result.clone().unwrap_or_else(|| json!({}))),
            }),
            _ => None,
        },
    )
    .await
}

async fn request_patch(id: &str, patch: Value, from: Option<String>) -> Result<Value, String> {
    let req_id = rumi_core::protocol::nid();
    let connection = super::hub_link::current().ok_or("rumi_cron 不可用")?;
    connect_and_wait(
        connection,
        ClientMsg::CronPatch {
            id: req_id.clone(),
            cron_id: id.to_string(),
            patch,
            from,
        },
        |msg| match msg {
            ServerMsg::CronPatchResult {
                id: rid,
                result,
                error,
            } if rid == &req_id => Some(match error {
                Some(message) => Err(message.clone()),
                None => Ok(result.clone().unwrap_or_else(|| json!({}))),
            }),
            _ => None,
        },
    )
    .await
}

async fn connect_and_wait<F>(
    connection: crate::client::device::HubCandidate,
    msg: ClientMsg,
    accept: F,
) -> Result<Value, String>
where
    F: Fn(&ServerMsg) -> Option<Result<Value, String>>,
{
    let connection = connection;
    let msg = msg;
    tokio::time::timeout(WAIT, async {
        let mut client =
            Client::connect_silent(&connection.host, connection.port, &connection.token)
                .await
                .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            _ => return Err("Hub 未确认 rumi_cron 登录".into()),
        }
        client
            .send(msg)
            .await
            .map_err(|error| format!("cron 请求写出失败：{error}"))?;
        loop {
            match client.recv().await {
                Some(Ok(message)) => {
                    if let Some(result) = accept(&message) {
                        return result;
                    }
                    if let ServerMsg::Err { message } = message {
                        return Err(message);
                    }
                }
                Some(Err(error)) => return Err(format!("cron 回执读取失败：{error}")),
                None => return Err("Hub 已断开，未取得 cron 回执".into()),
            }
        }
    })
    .await
    .map_err(|_| "rumi_cron 回执超时，执行状态未知；请先 list/show 核对，不要重发".to_string())?
}

/// 显式 from 优先（校验合法），否则取本机保存的身份；都没有就留空，
/// 由 Hub 回落工作区主人。不自动冒充创建人，归属仍由 Hub 判。
fn resolve_from(explicit: Option<String>) -> Result<Option<String>, String> {
    if let Some(from) = explicit
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        if !rumi_core::protocol::valid_source(&from) {
            return Err("from 非法（长度需 1-24，且不能含 /）".into());
        }
        return Ok(Some(from));
    }
    Ok(crate::client::saved_name())
}

/// 写操作统一入口：Hub 在本进程就走锁内本地派发，否则 TCP 回落到配置的 Hub。
async fn mutate(data: &Path, req: CronToolRequest) -> Result<Value, String> {
    if let Some(dispatch) = hub_dispatch() {
        return tokio::task::spawn_blocking(move || dispatch(req))
            .await
            .map_err(|error| format!("rumi_cron 执行任务失败：{error}"))?;
    }
    let (msg, phase) = match req {
        CronToolRequest::Put { def, from } => (ClientMsg::CronSave { def, from }, "saved"),
        CronToolRequest::Patch { id, patch, from } => {
            let log = data.join("log");
            let (def, changed) = edit::update_def(&log, &id, patch)?;
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            let receipt =
                request(data, ClientMsg::CronSave { def: text, from }, "updated").await?;
            return Ok(edit::with_update_receipt(receipt, changed));
        }
        CronToolRequest::Control { id, action, from } => {
            let from = from
                .filter(|value| !value.trim().is_empty())
                .ok_or("控制动作缺少 from（本机未保存身份）")?;
            (
                ClientMsg::CronControl {
                    id,
                    action,
                    from: Some(from),
                },
                "controlled",
            )
        }
    };
    request(data, msg, phase).await
}

async fn request(data: &Path, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let connection = match super::hub_link::current() {
        Some(connection) => connection,
        None => rpc_target(data, "rumi_cron 不可用")?,
    };
    tokio::time::timeout(WAIT, async {
        let mut client =
            Client::connect_silent(&connection.host, connection.port, &connection.token)
                .await
                .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        match client.recv().await {
            Some(Ok(ServerMsg::Ok { .. })) => {}
            Some(Ok(ServerMsg::Err { message })) => return Err(message),
            _ => return Err("Hub 未确认 rumi_cron 登录".into()),
        }
        client
            .send(msg)
            .await
            .map_err(|error| format!("cron 请求写出失败：{error}"))?;
        loop {
            match client.recv().await {
                Some(Ok(ServerMsg::Sys { text, .. })) => {
                    return Ok(json!({"phase":phase,"status":"ok","note":text}));
                }
                Some(Ok(ServerMsg::Err { message })) => return Err(message),
                Some(Ok(_)) => continue,
                Some(Err(error)) => return Err(format!("cron 回执读取失败：{error}")),
                None => return Err("Hub 已断开，未取得 cron 回执".into()),
            }
        }
    })
    .await
    .map_err(|_| "rumi_cron 回执超时，执行状态未知；请先 list/show 核对，不要重发".to_string())?
}