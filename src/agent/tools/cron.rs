use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rumi_core::client::Client;
use rumi_core::protocol::{ClientMsg, CronAction, ServerMsg, TaskAction};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::dispatch_log::archive_clean;
use crate::dispatch_log::cron::{self, CardStep, CronDef};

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
        "管理定时任务：增删改查、试运行和归档清理；新建或更新后按计划直接运行。工作区主人可管任何人建的，其他用户只能管自己建的。update 的 patch 传 {\"self_heal\":{}} 设为自愈复盘（可给 window_hours／min_count／min_threads，传 null 取消）。任务卡策略字段 steps／acceptance／no_go／scope_note／goal 可写进 card，也可直接写在 patch 顶层。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["list","show","create","update","run","dry","pause","resume","delete","builtin","clean_plan","clean_archive","clean_verify","clean_remove"]},
                "id":{"type":"string","description":"定时任务 ID"},
                "from":{"type":"string","description":"代操作人的姓名；通常省略"},
                "date":{"type":"string","description":"归档清理日期，格式 YYYY-MM-DD"},
                "name":{"type":"string","description":"内置模板名"},
                "def":{"type":"object","description":"新建定时任务的完整配置"},
                "patch":{"type":"object","description":"定时任务更新内容；card 内的 steps／acceptance／no_go／scope_note／goal 也可直接写在顶层，数组整体替换"}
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

/// 回执补两句：被改字段的改后现值，以及「只影响下次建卡」的语义边界。
fn with_update_receipt(receipt: Value, changed: Value) -> Value {
    let mut receipt = receipt;
    if let Value::Object(fields) = &mut receipt {
        fields.insert("changed".into(), changed);
        fields.insert(
            "scope".into(),
            json!("cron 定义改动只影响下一次建卡，不影响已派出或在跑的任务卡"),
        );
    }
    receipt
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

/// 写在顶层也照收的 card 字段：路由进 card 后再走同一套 merge，不开第二套合并逻辑。
const CARD_ALIASES: [&str; 5] = ["steps", "acceptance", "no_go", "scope_note", "goal"];

/// card 内字段但本轮不做顶层别名：错误文案里点明归属，别让人以为是拼错了。
const CARD_ONLY: [&str; 3] = ["title", "kind", "decisions"];

/// 运行期字段：由 hub 自己维护，patch 里出现一律拒。
const RUNTIME_KEYS: [&str; 7] = [
    "id",
    "created_by",
    "runs",
    "last_due",
    "fail_streak",
    "paused_reason",
    "next_run",
];

/// 定义里允许 patch 的顶层字段（card 单独处理，见 `normalize_patch`）。
const SAVE_KEYS: [&str; 13] = [
    "name",
    "schedule",
    "tz",
    "machine",
    "runner",
    "on_miss",
    "on_overlap",
    "on_fail",
    "defer_when_busy",
    "enabled",
    "dry_run",
    "confirm_first",
    "self_heal",
];

/// 把顶层别名与嵌套 card 归一到一份 patch：别名塞进 card，卡内子键照收。
fn normalize_patch(patch: Value) -> Result<Value, String> {
    let Value::Object(fields) = patch else {
        return Err("update patch 必须是对象".into());
    };
    let mut out = serde_json::Map::new();
    let mut card = serde_json::Map::new();
    for (key, value) in fields {
        if CARD_ALIASES.contains(&key.as_str()) {
            if card.insert(key.clone(), value).is_some() {
                return Err(format!(
                    "字段 {key} 同时写在顶层与 card 内，只写一处（card.{key} 或 {key}）"
                ));
            }
            continue;
        }
        if key == "card" {
            let Value::Object(nested) = value else {
                return Err("card 必须是对象".into());
            };
            for (inner, value) in nested {
                if card.insert(inner.clone(), value).is_some() {
                    return Err(format!(
                        "字段 {inner} 同时写在顶层与 card 内，只写一处（card.{inner} 或 {inner}）"
                    ));
                }
            }
            continue;
        }
        if SAVE_KEYS.contains(&key.as_str()) {
            out.insert(key, value);
            continue;
        }
        if CARD_ONLY.contains(&key.as_str()) {
            return Err(format!("不可更新字段 {key} → 应为 card.{key}"));
        }
        if RUNTIME_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "不可更新字段 {key}（运行期字段，只能由 hub 自己维护）"
            ));
        }
        return Err(format!("不可更新字段 {key}"));
    }
    if card.is_empty() && out.is_empty() {
        return Err("update patch 不能为空对象".into());
    }
    if !card.is_empty() {
        out.insert("card".into(), Value::Object(card));
    }
    Ok(Value::Object(out))
}

/// card 子键的值校验 + 回执用的现值摘要。校验不过就不往下走，盘上不会动。
fn inspect_card_patch(card: &serde_json::Map<String, Value>) -> Result<Value, String> {
    let mut seen = serde_json::Map::new();
    if let Some(value) = card.get("steps") {
        let steps: Vec<CardStep> =
            serde_json::from_value(value.clone()).map_err(|e| format!("steps 格式不对：{e}"))?;
        validate_steps(&steps)?;
        let items: Vec<Value> = steps
            .iter()
            .map(|step| json!({"n":step.n,"title":step.title}))
            .collect();
        seen.insert("steps".into(), json!({"count":steps.len(),"items":items}));
    }
    if let Some(value) = card.get("acceptance") {
        let items: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|e| format!("acceptance 格式不对（应是字符串数组）：{e}"))?;
        let limit = crate::dispatch_log::task::CARD_ACCEPTANCE_MAX;
        if items.len() > limit {
            return Err(format!(
                "acceptance {} 条超过上限 {limit} 条；请合并后再写",
                items.len()
            ));
        }
        for (index, item) in items.iter().enumerate() {
            if item.trim().is_empty() {
                return Err(format!("acceptance 第 {} 条为空", index + 1));
            }
        }
        seen.insert("acceptance".into(), json!(items));
    }
    if let Some(value) = card.get("no_go") {
        let items: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|e| format!("no_go 格式不对（应是字符串数组）：{e}"))?;
        for (index, item) in items.iter().enumerate() {
            if item.trim().is_empty() {
                return Err(format!("no_go 第 {} 条为空", index + 1));
            }
        }
        seen.insert("no_go".into(), json!(items));
    }
    for key in ["goal", "scope_note"] {
        if let Some(value) = card.get(key) {
            let text = value.as_str().ok_or_else(|| format!("{key} 应是字符串"))?;
            if text.trim().is_empty() {
                return Err(format!("{key} 不能为空"));
            }
            seen.insert(key.into(), json!(text));
        }
    }
    Ok(json!({"card":Value::Object(seen)}))
}

/// 步骤自洽：n 从 1 起连续唯一，deps 只指向存在的 n、不许自依赖，标题/目标/核对不能全空。
fn validate_steps(steps: &[CardStep]) -> Result<(), String> {
    let mut numbers: Vec<u32> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if step.n == 0 {
            return Err(format!("steps 第 {} 条的 n 不能为 0", index + 1));
        }
        if numbers.contains(&step.n) {
            return Err(format!("steps 第 {} 条的 n={} 重复", index + 1, step.n));
        }
        if step.title.trim().is_empty()
            && step.target.trim().is_empty()
            && step.check.trim().is_empty()
        {
            return Err(format!(
                "steps 第 {} 条（n={}）的 title／target／check 不能全空",
                index + 1,
                step.n
            ));
        }
        numbers.push(step.n);
    }
    let mut sorted = numbers.clone();
    sorted.sort_unstable();
    for (index, n) in sorted.iter().enumerate() {
        let want = index as u32 + 1;
        if *n != want {
            return Err(format!(
                "steps 的 n 必须从 1 起连续：缺 n={want}（现有 {sorted:?}）"
            ));
        }
    }
    for step in steps {
        for dep in &step.deps {
            if *dep == step.n {
                return Err(format!(
                    "steps 第 {} 条（n={}）不能依赖自己",
                    step.n, step.n
                ));
            }
            if !numbers.contains(dep) {
                return Err(format!(
                    "steps 第 {} 条（n={}）的 deps 指向不存在的 n={dep}",
                    step.n, step.n
                ));
            }
        }
    }
    Ok(())
}

fn update_def(log: &Path, id: &str, patch: Value) -> Result<(CronDef, Value), String> {
    let old = cron::load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    let patch = normalize_patch(patch)?;
    let changed = match patch.get("card") {
        Some(Value::Object(card)) => inspect_card_patch(card)?,
        _ => json!({}),
    };
    let mut merged = serde_json::to_value(old).map_err(|error| error.to_string())?;
    let plain_keys: Vec<String> = patch
        .as_object()
        .map(|fields| {
            fields
                .keys()
                .filter(|key| key.as_str() != "card")
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    merge_update(&mut merged, patch)?;
    let def =
        serde_json::from_value(merged).map_err(|error| format!("更新字段类型不对：{error}"))?;
    // 回执贴改后现值，便于回读核对。
    let mut changed = changed;
    let current = serde_json::to_value(&def).map_err(|error| error.to_string())?;
    if let Value::Object(fields) = &mut changed {
        for key in plain_keys {
            if let Some(value) = current.get(&key) {
                fields.insert(key, value.clone());
            }
        }
    }
    Ok((def, changed))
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

/// 本机 hub 口令：先 rumi.key 的 hub_token，再 {data}/hub.token 文件。
fn local_hub_token(data: &Path) -> Option<String> {
    crate::config::hub_token(data)
}

async fn request(data: &Path, msg: ClientMsg, phase: &str) -> Result<Value, String> {
    let connection = resolve_connection(data)?;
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
    use crate::dispatch_log::cron::CardTemplate;

    fn temp_log(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-cron-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn probe(log: &Path) -> CronDef {
        let mut def = CronDef {
            id: "c-probe".into(),
            name: "探针".into(),
            ..Default::default()
        };
        def.card = CardTemplate {
            title: "探针卡".into(),
            goal: "验证 update".into(),
            acceptance: vec!["旧验收".into()],
            steps: vec![CardStep {
                n: 1,
                title: "第一步".into(),
                target: "跑".into(),
                check: "过".into(),
                deps: vec![],
                dry: false,
            }],
            ..Default::default()
        };
        cron::save(log, &def).expect("写定义");
        def
    }

    fn step(n: u32, deps: Vec<u32>) -> Value {
        json!({"n":n,"title":format!("第{n}步"),"target":"做","check":"过","deps":deps})
    }

    #[test]
    fn flat_steps_alias_updates_card() {
        let log = temp_log("flat-steps");
        probe(&log);
        let (def, changed) = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(2, vec![1])]}),
        )
        .expect("扁平 steps 可改");
        assert_eq!(def.card.steps.len(), 2);
        assert_eq!(def.card.steps[1].deps, vec![1]);
        assert_eq!(changed["card"]["steps"]["count"], json!(2));
        assert_eq!(
            changed["card"]["steps"]["items"][0]["title"],
            json!("第1步")
        );
        // 发给 hub 的正文与内存一致：序列化再读回还是同样两条
        let text = serde_json::to_string(&def).expect("序列化");
        let roundtrip: CronDef = serde_json::from_str(&text).expect("回读");
        assert_eq!(roundtrip.card.steps.len(), 2);
    }

    #[test]
    fn nested_card_and_flat_alias_agree() {
        let flat_log = temp_log("agree-flat");
        probe(&flat_log);
        let (flat, _) = update_def(
            &flat_log,
            "c-probe",
            json!({"scope_note":"窄口径","steps":[step(1, vec![])]}),
        )
        .expect("扁平写法");
        let nested_log = temp_log("agree-nested");
        probe(&nested_log);
        let (nested, _) = update_def(
            &nested_log,
            "c-probe",
            json!({"card":{"scope_note":"窄口径","steps":[step(1, vec![])]}}),
        )
        .expect("嵌套写法");
        assert_eq!(flat.card, nested.card);
        assert_eq!(flat.card.scope_note, "窄口径");
        // 两种写法只给一处：叠着写会被拒
        let both = update_def(
            &flat_log,
            "c-probe",
            json!({"steps":[step(1, vec![])], "card":{"steps":[step(1, vec![])]}}),
        );
        assert!(both.unwrap_err().contains("只写一处"));
    }

    #[test]
    fn non_contiguous_steps_rejected() {
        let log = temp_log("gap");
        probe(&log);
        let error = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(3, vec![])]}),
        )
        .unwrap_err();
        assert!(error.contains("必须从 1 起连续"), "{error}");
        assert!(error.contains("缺 n=2"), "{error}");
        // 拒了就不动盘
        let reloaded = cron::load(&log, "c-probe").expect("回读");
        assert_eq!(reloaded.card.steps.len(), 1);
        assert_eq!(reloaded.card.steps[0].title, "第一步");
    }

    #[test]
    fn dangling_and_self_deps_rejected() {
        let log = temp_log("deps");
        probe(&log);
        let error = update_def(&log, "c-probe", json!({"steps":[step(1, vec![9])]})).unwrap_err();
        assert!(error.contains("deps 指向不存在的 n=9"), "{error}");
        let error = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(2, vec![2])]}),
        )
        .unwrap_err();
        assert!(error.contains("不能依赖自己"), "{error}");
        let error = update_def(&log, "c-probe", json!({"steps":[step(2, vec![])]})).unwrap_err();
        assert!(error.contains("缺 n=1"), "{error}");
    }

    #[test]
    fn acceptance_limit_and_empty_items_rejected() {
        let log = temp_log("acceptance");
        probe(&log);
        let too_many = json!({"acceptance":["a","b","c","d","e","f"]});
        let error = update_def(&log, "c-probe", too_many).unwrap_err();
        assert!(error.contains("超过上限 5 条"), "{error}");
        let blank = update_def(&log, "c-probe", json!({"acceptance":["a","  "]})).unwrap_err();
        assert!(blank.contains("第 2 条为空"), "{blank}");
        let empty_no_go = update_def(&log, "c-probe", json!({"no_go":["","x"]})).unwrap_err();
        assert!(empty_no_go.contains("no_go 第 1 条为空"), "{empty_no_go}");
        let (def, changed) =
            update_def(&log, "c-probe", json!({"acceptance":["a","b"]})).expect("两条可以");
        assert_eq!(def.card.acceptance, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(changed["card"]["acceptance"], json!(["a", "b"]));
    }

    #[test]
    fn unknown_and_layered_keys_rejected_with_hint() {
        let log = temp_log("keys");
        probe(&log);
        let layered = update_def(&log, "c-probe", json!({"title":"换标题"})).unwrap_err();
        assert!(layered.contains("不可更新字段 title"), "{layered}");
        assert!(layered.contains("应为 card.title"), "{layered}");
        let runtime = update_def(&log, "c-probe", json!({"next_run":1})).unwrap_err();
        assert!(runtime.contains("运行期字段"), "{runtime}");
        let unknown = update_def(&log, "c-probe", json!({"whatever":1})).unwrap_err();
        assert_eq!(unknown, "不可更新字段 whatever");
    }

    #[test]
    fn existing_whitelist_fields_still_work() {
        let log = temp_log("whitelist");
        probe(&log);
        let (def, changed) = update_def(&log, "c-probe", json!({"enabled":false,"machine":"mac"}))
            .expect("照旧可改");
        assert!(!def.enabled);
        assert_eq!(def.machine, "mac");
        // 只改调度字段时不编造 card 摘要，但贴出被改字段的新值
        assert!(changed.get("card").is_none());
        assert_eq!(changed["enabled"], json!(false));
        assert_eq!(changed["machine"], json!("mac"));
        assert_eq!(def.card.acceptance, vec!["旧验收".to_string()]);
    }
}
