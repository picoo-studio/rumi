use std::path::{Path, PathBuf};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, CronAction, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::client::device::rpc_target;
use crate::integrations::cron::{self, edit};
use crate::integrations::cron::edit::{list, parse_def, show, update_def, with_update_receipt};
use crate::ledger::archive_clean;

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

pub(super) async fn call(args: Value) -> Result<Value, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("cron 通道参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    let data = crate::data_dir_or_default();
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
            let (def, changed) = update_def(&log, &id, patch)?;
            let from = args
                .from
                .clone()
                .or_else(|| {
                    (!def.created_by.from.trim().is_empty()).then_some(def.created_by.from.clone())
                })
                .ok_or("update 缺少 from")?;
            let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
            let receipt = request(
                &data,
                ClientMsg::CronSave {
                    def: text,
                    from: Some(from),
                },
                "update",
            )
            .await?;
            Ok(with_update_receipt(receipt, changed))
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
            let dir = archive_root(&data, &date)?;
            let index = archive_clean::verify(&data, &dir)?;
            Ok(json!({"phase":"clean_verify","date":date,"count":index.len()}))
        }
        Action::CleanRemove => {
            let date = args.date.ok_or("clean_remove 需要 date")?;
            let dir = archive_root(&data, &date)?;
            let index = archive_clean::verify(&data, &dir)
                .map_err(|error| format!("校验没过，不移除：{error}"))?;
            for entry in &index {
                let from = args.from.clone().unwrap_or_else(|| entry.from.clone());
                request(
                    &data,
                    ClientMsg::TaskControl {
                        id: entry.id.clone(),
                        action: TaskAction::Delete,
                        text: None,
                        from: Some(from),
                    },
                    "clean_remove_delete_task",
                )
                .await
                .map_err(|error| format!("hub 删除 {} 失败，停止移除：{error}", entry.id))?;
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
    edit::require_id(args.id.as_deref())
}

fn archive_root(data: &Path, date: &str) -> Result<PathBuf, String> {
    if date.is_empty()
        || !date
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return Err("日期不合法".into());
    }
    Ok(data.join("log/archive").join(date))
}

async fn request(data: &Path, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let connection = rpc_target(data, "cron 通道不可用")?;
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
