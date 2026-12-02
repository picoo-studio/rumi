use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, CronAction, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::dispatch_log::archive_clean;
use crate::dispatch_log::cron::{self, CronDef};

pub struct Cron;

const WAIT: Duration = Duration::from_secs(10);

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
    Builtin,
    CleanPlan,
    CleanArchive,
    CleanVerify,
    CleanRemove,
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
            "approve" => Err(
                "定时任务不再需要首次放行，创建或更新后会按计划直接运行。如需立即跑一次，用 action=run。".into(),
            ),
            "builtin" => Ok(Self::Builtin),
            "clean_plan" => Ok(Self::CleanPlan),
            "clean_archive" => Ok(Self::CleanArchive),
            "clean_verify" => Ok(Self::CleanVerify),
            "clean_remove" => Ok(Self::CleanRemove),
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
    date: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    def: Option<Value>,
    #[serde(default)]
    patch: Option<Value>,
}

impl Tool for Cron {
    fn name(&self) -> &'static str {
        "rumi_cron"
    }

    fn description(&self) -> &'static str {
        "管理定时任务：增删改查、试运行和归档清理（clean_plan/clean_archive/clean_verify/clean_remove 是独立的清理操作，不属常规动作）。新建或更新后按计划直接运行，不需要放行。from 通常省略：create 记为工作区主人，其余动作默认用创建人。工作区主人和代主人执行的 rumi 可以对任何人建的定时任务做全部动作（update/run/dry/pause/resume/delete）；其他用户只能管理自己创建的。 update 的 patch 传 {\"self_heal\":{}} 把定时任务设为自愈复盘：到点先由代码按工具失败签名汇总（默认近 24 小时、同一签名≥3 次或≥2 个会话），只有新签名才派给模型复盘，错过运行总会补跑一次；可选 window_hours/min_count/min_threads，传 {\"self_heal\":null} 取消。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["list","show","create","update","run","dry","pause","resume","delete","builtin","clean_plan","clean_archive","clean_verify","clean_remove"]},
                "id":{"type":"string","description":"cron id for show/update/run/dry/pause/resume/delete"},
                "from":{"type":"string","description":"通常省略。只在代他人操作时填人名；不要填设备名或 rumi"},
                "date":{"type":"string","description":"YYYY-MM-DD for clean_archive/clean_verify/clean_remove"},
                "name":{"type":"string","description":"builtin template name; currently daily-archive"},
                "def":{"type":"object","description":"full cron definition for create"},
                "patch":{"type":"object","description":"partial cron update patch for update"}
            },
            "required":["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let args = args.clone();
        super::run_async_in_new_thread(
            "rumi_cron 运行时创建失败",
            "rumi_cron 线程异常退出",
            move || async move { call_async(&args).await },
        )
    }
}

pub(crate) async fn call_async(args: &Value) -> Result<Value, String> {
    let args: Args = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_cron 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    let data = crate::data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None));
    let log = data.join("log");
    match action {
        Action::List => list(&log),
        Action::Show => show(&log, require_id(&args)?),
        Action::Create => {
            let def = parse_def(args.def.ok_or("create 需要 def")?)?;
            // 不给 from 时由 Hub 记为工作区主人。
            let from = args
                .from
                .clone()
                .or_else(|| {
                    let name = def.created_by.from.clone();
                    (!name.trim().is_empty()).then_some(name)
                })
                .filter(|from| !from.trim().is_empty());
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            request(&data, ClientMsg::CronSave { def: text, from }, "create").await
        }
        Action::Update => {
            let id = require_id(&args)?.to_string();
            let patch = args.patch.clone().ok_or("update 需要 patch")?;
            let def = update_def(&log, &id, patch)?;
            let from = args
                .from
                .clone()
                .or_else(|| {
                    (!def.created_by.from.trim().is_empty()).then_some(def.created_by.from.clone())
                })
                .ok_or("update 缺少 from")?;
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            request(
                &data,
                ClientMsg::CronSave {
                    def: text,
                    from: Some(from),
                },
                "update",
            )
            .await
        }
        Action::Run | Action::Dry | Action::Pause | Action::Resume | Action::Delete => {
            let id = require_id(&args)?;
            let from = args
                .from
                .clone()
                .or_else(|| cron::load(&log, id).map(|d| d.created_by.from))
                .filter(|s| !s.trim().is_empty())
                .ok_or("控制动作缺少 from（且找不到创建人）")?;
            let action = match action {
                Action::Run => CronAction::Run,
                Action::Dry => CronAction::Dry,
                Action::Pause => CronAction::Pause,
                Action::Resume => CronAction::Resume,
                Action::Delete => CronAction::Delete,
                _ => unreachable!(),
            };
            request(
                &data,
                ClientMsg::CronControl {
                    id: id.to_string(),
                    action,
                    from: Some(from),
                },
                "control",
            )
            .await
        }
        Action::Builtin => {
            let name = args.name.as_deref().unwrap_or("daily-archive");
            if name != "daily-archive" {
                return Err(format!("没有内置模板 {name}（现有：daily-archive）"));
            }
            let from = args
                .from
                .clone()
                .filter(|s| !s.trim().is_empty())
                .ok_or("builtin 缺少 from")?;
            let def = archive_clean::builtin(&from, rumi_core::protocol::now_ms() as i64);
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            request(
                &data,
                ClientMsg::CronSave {
                    def: text,
                    from: Some(from),
                },
                "builtin",
            )
            .await
        }
        Action::CleanPlan => {
            let plan = archive_clean::plan(&data, archive_clean::DEFAULT_LIMIT);
            Ok(json!({"phase":"clean_plan","plan":plan}))
        }
        Action::CleanArchive => {
            let date = args.date.unwrap_or_else(|| {
                archive_clean::date_of(rumi_core::protocol::now_ms() as i64, "Asia/Shanghai")
            });
            let plan = archive_clean::plan(&data, archive_clean::DEFAULT_LIMIT);
            if plan.entries.is_empty() {
                return Err("没有可归档的任务".into());
            }
            let dir = archive_clean::archive(&data, &date, &plan)?;
            Ok(json!({
                "phase":"clean_archive",
                "date":date,
                "count":plan.entries.len(),
                "dir":dir.display().to_string(),
                "anomaly":plan.anomaly
            }))
        }
        Action::CleanVerify => {
            let date = args.date.ok_or("clean_verify 需要 date")?;
            let dir = archive_root(&data, &date);
            let index = archive_clean::verify(&data, &dir)?;
            Ok(json!({"phase":"clean_verify","date":date,"count":index.len()}))
        }
        Action::CleanRemove => {
            let date = args.date.ok_or("clean_remove 需要 date")?;
            let dir = archive_root(&data, &date);
            let index = archive_clean::verify(&data, &dir)
                .map_err(|error| format!("校验没过，不移除：{error}"))?;
            for entry in &index {
                let from = args.from.clone().unwrap_or_else(|| entry.from.clone());
                // 归档只在本机 data 里，删除必须打本机 hub：prefer-hub 指向别的设备时，
                // 那边的视图里没有这些任务，只会回"任务不存在或不可见"。
                request_local(
                    &data,
                    ClientMsg::TaskControl {
                        id: entry.id.clone(),
                        action: TaskAction::Delete,
                        from: Some(from.clone()),
                    },
                    "clean_remove_delete_task",
                )
                .await
                .map_err(|error| {
                    format!(
                        "hub 删除 {}（from={from}）失败，停止移除：{error}",
                        entry.id
                    )
                })?;
            }
            // 索引刚在上面校验过；hub 删除会改写记录，不能再拿源文件重校验一次。
            let removed = archive_clean::remove_verified(&data, &dir, &index)?;
            Ok(
                json!({"phase":"clean_remove","date":date,"removed":removed,"dir":dir.display().to_string()}),
            )
        }
    }
}

fn require_id(args: &Args) -> Result<&str, String> {
    args.id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("id 不能为空".into())
}

fn parse_def(value: Value) -> Result<CronDef, String> {
    let def: CronDef =
        serde_json::from_value(value).map_err(|error| format!("定义 JSON 格式不对：{error}"))?;
    validate_def(&def)?;
    Ok(def)
}

/// 建卡前置校验：空标题/空目标的任务卡历史上能建出来，跑起来就是一张没法验收的空卡。
fn validate_def(def: &CronDef) -> Result<(), String> {
    let title = def.card.title.trim();
    let goal = def.card.goal.trim();
    if title.is_empty() && goal.is_empty() {
        if def.name.trim().is_empty() {
            return Err("create 需要 name，或 card.title 与 card.goal".into());
        }
        return Ok(());
    }
    if title.is_empty() {
        return Err("card.title 不能为空（任务卡首行即标题）".into());
    }
    if goal.is_empty() {
        return Err("card.goal 不能为空（任务卡需要目标）".into());
    }
    Ok(())
}

fn archive_root(data: &Path, date: &str) -> PathBuf {
    data.join("log/archive").join(date)
}

fn list(log: &Path) -> Result<Value, String> {
    let rows: Vec<Value> = cron::load_all(log)
        .into_iter()
        .map(|def| {
            json!({
                "id":def.id,
                "name":def.name,
                "enabled":def.enabled,
                "next_run":def.next_run,
                "schedule":def.schedule
            })
        })
        .collect();
    Ok(json!({"phase":"listed","crons":rows}))
}

fn show(log: &Path, id: &str) -> Result<Value, String> {
    let def = cron::load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    let runs = cron::load_runs(log, id);
    Ok(json!({"phase":"shown","cron":def,"runs":runs}))
}

fn merge_update(target: &mut Value, patch: Value) -> Result<(), String> {
    if let Value::Object(fields) = patch {
        let object = target.as_object_mut().ok_or("更新字段类型不对")?;
        for (key, value) in fields {
            let field = object
                .get_mut(&key)
                .ok_or_else(|| format!("未知更新字段 {key}"))?;
            merge_update(field, value)?;
        }
    } else {
        *target = patch;
    }
    Ok(())
}

fn update_def(log: &Path, id: &str, patch: Value) -> Result<CronDef, String> {
    let old = cron::load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    let fields = patch.as_object().ok_or("update patch 必须是对象")?;
    if fields.is_empty() {
        return Err("update patch 不能为空对象".into());
    }
    for key in fields.keys() {
        if !matches!(
            key.as_str(),
            "name"
                | "schedule"
                | "tz"
                | "machine"
                | "runner"
                | "card"
                | "on_miss"
                | "on_overlap"
                | "on_fail"
                | "enabled"
                | "dry_run"
                | "confirm_first"
                | "self_heal"
        ) {
            return Err(format!("不可更新字段 {key}"));
        }
    }
    let mut merged = serde_json::to_value(old).map_err(|error| error.to_string())?;
    merge_update(&mut merged, patch)?;
    serde_json::from_value(merged).map_err(|error| format!("更新字段类型不对：{error}"))
}

struct Connection {
    host: String,
    port: u16,
    token: String,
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
        "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），rumi_cron 不可用",
    )?;
    Ok(Connection {
        host,
        port: port.unwrap_or(8787),
        token: token.unwrap_or_default(),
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

/// 本机 hub 的连接参数：`hub.json` 里有 launch 说明本机跑着 hub，配 `hub.token` 才用。
fn local_connection(data: &Path) -> Option<Connection> {
    let (host, port) = local_hub_address(data)?;
    Some(Connection {
        host,
        port,
        token: local_hub_token(data).unwrap_or_default(),
    })
}

/// 打本机 hub；没有本机 hub 才退回 prefer-hub。改本地 data 的操作（如 clean_remove）
/// 必须走这条，否则会把请求发到别的设备上去。
async fn request_local(data: &Path, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let connection = match local_connection(data) {
        Some(connection) => connection,
        None => resolve_connection(data)?,
    };
    send_recv(&connection, msg, phase).await
}

async fn request(data: &Path, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let connection = resolve_connection(data)?;
    send_recv(&connection, msg, phase).await
}

async fn send_recv(connection: &Connection, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let mut client = Client::connect_silent(&connection.host, connection.port, &connection.token)
        .await
        .map_err(|error| format!("连接 Hub 失败：{error}"))?;
    match tokio::time::timeout(WAIT, client.recv()).await {
        Ok(Some(Ok(ServerMsg::Ok { .. }))) => {}
        Ok(Some(Ok(ServerMsg::Err { message }))) => return Err(format!("进不去: {message}")),
        _ => return Err("登录没有回应".into()),
    }
    client.send(msg).await.map_err(|error| error.to_string())?;
    loop {
        match tokio::time::timeout(WAIT, client.recv()).await {
            Ok(Some(Ok(ServerMsg::Sys { text, .. }))) => {
                return Ok(json!({"phase":phase,"status":"ok","note":text}));
            }
            Ok(Some(Ok(ServerMsg::Err { message }))) => return Err(message),
            Ok(Some(Ok(_))) => continue,
            _ => return Err("hub 没有回应（旧 hub 不认 cron 消息，需升级重启）".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def_with(card: Value) -> CronDef {
        serde_json::from_value(json!({
            "name": "虚构定时",
            "schedule": {"kind": "daily", "at": "09:00"},
            "card": card
        }))
        .unwrap()
    }

    #[test]
    fn create_rejects_card_missing_title_or_goal() {
        let cases = [
            (
                json!({"title": "  ", "goal": "有目标"}),
                "card.title 不能为空",
            ),
            (
                json!({"title": "有标题", "goal": " "}),
                "card.goal 不能为空",
            ),
        ];
        for (card, expect) in cases {
            let error = validate_def(&def_with(card)).unwrap_err();
            assert!(error.contains(expect), "{error}");
        }
        assert!(validate_def(&def_with(json!({"title": "标题", "goal": "目标"}))).is_ok());
        // 完全不用卡片模板时，name 仍要能当标题。
        assert!(validate_def(&def_with(json!({}))).is_ok());
    }

    #[test]
    fn create_requires_name_when_card_is_empty() {
        let mut def = def_with(json!({}));
        def.name = "  ".into();
        let error = validate_def(&def).unwrap_err();
        assert!(error.contains("name"), "{error}");
    }
}
