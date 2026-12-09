use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::Tool;

pub struct Bot;

/// bot 身份只存短文本；可复用的知识进 `rumi_note` 笔记，不塞进 bot 记录。
/// duty 正文不进 `bots.json`，落盘 `{data}/bots/{bot}/duty.md`：它是执行器提示词
/// 本体的全文，体量按提示词算，不受身份短文本上限约束。
const MAX_DISPLAY_NAME_CHARS: usize = 40;
const MAX_DESCRIPTION_CHARS: usize = 200;

/// 内嵌兜底人格：仓库里的 `bots/rumi/duty.md` 编译进来。盘上文件缺失时用它，
/// 保证 rumi 不会因为少一个文件就无人格启动。
pub(crate) const EMBEDDED_RUMI_DUTY: &str = include_str!("../../../bots/rumi/duty.md");

fn identity_error(label: &str, value: &str, max: usize) -> Option<String> {
    let chars = value.trim().chars().count();
    if chars > max {
        return Some(format!(
            "{label} {chars} 字，超过 {max} 字上限：bot 身份只存短描述，可复用的知识请写 rumi_note 笔记"
        ));
    }
    None
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    /// 执行器归属：只给写了同值 scope（或没写 scope）的 R- 笔记进开场。
    #[serde(default)]
    rules_scope: Option<String>,
    /// 职责正文全文；落盘 `bots/{bot}/duty.md`，不进 `bots.json`。
    #[serde(default)]
    duty: Option<String>,
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    from_bot: Option<String>,
    #[serde(default)]
    to_bot: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Create,
    List,
    Get,
    Update,
    Archive,
    StartSession,
    StopSession,
    ListSessions,
    Send,
    ListMessages,
}

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "create" => Ok(Self::Create),
            "list" => Ok(Self::List),
            "get" => Ok(Self::Get),
            "update" => Ok(Self::Update),
            "archive" => Ok(Self::Archive),
            "start_session" => Ok(Self::StartSession),
            "stop_session" => Ok(Self::StopSession),
            "list_sessions" => Ok(Self::ListSessions),
            "send" => Ok(Self::Send),
            "list_messages" => Ok(Self::ListMessages),
            other => Err(format!("未知 action: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct BotRecord {
    bot: String,
    display_name: String,
    description: String,
    /// 执行器归属（同 `RenderOpts.scope`）；空＝全量注入。
    rules_scope: String,
    archived: bool,
    created_ms: u64,
    updated_ms: u64,
}

impl Default for BotRecord {
    fn default() -> Self {
        Self {
            bot: String::new(),
            display_name: String::new(),
            description: String::new(),
            rules_scope: String::new(),
            archived: false,
            created_ms: 0,
            updated_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct BotSession {
    id: String,
    bot: String,
    title: String,
    context: String,
    task_id: String,
    started_ms: u64,
    stopped_ms: Option<u64>,
    status: String,
}

impl Default for BotSession {
    fn default() -> Self {
        Self {
            id: String::new(),
            bot: String::new(),
            title: String::new(),
            context: String::new(),
            task_id: String::new(),
            started_ms: 0,
            stopped_ms: None,
            status: "running".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct BotMessage {
    id: String,
    from_bot: String,
    to_bot: String,
    text: String,
    task_id: String,
    session_id: String,
    ts_ms: u64,
}

impl Default for BotMessage {
    fn default() -> Self {
        Self {
            id: String::new(),
            from_bot: String::new(),
            to_bot: String::new(),
            text: String::new(),
            task_id: String::new(),
            session_id: String::new(),
            ts_ms: 0,
        }
    }
}

impl Tool for Bot {
    fn name(&self) -> &'static str {
        "rumi_bot"
    }

    fn description(&self) -> &'static str {
        "管理 bot 身份、会话和消息。bot 就是执行器身份：duty 写职责正文、rules_scope 定 R- 笔记归属，派 job 时按这两个字段拼开场。start_session 只开普通会话；任务会话里拒绝 send，任务交流走 rumi_task。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["create","list","get","update","archive","start_session","stop_session","list_sessions","send","list_messages"]},
                "bot":{"type":"string","description":"bot 名"},
                "display_name":{"type":"string"},
                "description":{"type":"string"},
                "rules_scope":{"type":"string","description":"执行器归属：只把同 scope 的 R- 笔记注入开场；空＝全量"},
                "duty":{"type":"string","description":"职责正文全文，落盘 bots/{bot}/duty.md"},
                "include_archived":{"type":"boolean","description":"是否包含已归档 bot"},
                "session_id":{"type":"string","description":"会话 ID"},
                "title":{"type":"string","description":"会话标题"},
                "context":{"type":"string","description":"会话摘要"},
                "task_id":{"type":"string","description":"任务 ID"},
                "from_bot":{"type":"string","description":"发送方 bot"},
                "to_bot":{"type":"string","description":"接收方 bot"},
                "text":{"type":"string","description":"消息正文"},
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":"返回数量上限"}
            },
            "required":["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let data = crate::data_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::cli::data_dir(None));
        execute(&data, args, None)
    }

    fn call_task(&self, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
        let data = crate::data_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::cli::data_dir(None));
        execute(&data, args, task_ctx)
    }
}

pub(crate) async fn call_async_task(args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    let data = crate::data_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::cli::data_dir(None));
    execute(&data, args, task_ctx)
}

fn execute(data: &Path, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    let args: Args = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_bot 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    match action {
        Action::StartSession | Action::Send => {
            if args.task_id.is_some() {
                return Err(format!(
                    "start_session/send 不再接受 task_id；任务相关工作走 rumi_task（create 或 handoff）"
                ));
            }
            if action == Action::Send && task_ctx.is_some() {
                return Err(
                    "任务会话里不能用 rumi_bot.send；转交任务用 rumi_task.handoff，rumi_bot.send 只接非任务通知"
                        .into(),
                );
            }
        }
        _ => {}
    }
    let mut bots: Vec<BotRecord> = load_json(&bots_path(data))?;
    let mut sessions: Vec<BotSession> = load_json(&sessions_path(data))?;
    let mut messages: Vec<BotMessage> = load_json(&messages_path(data))?;
    match action {
        Action::Create => create_bot(data, &mut bots, &args),
        Action::List => list_bots(&bots, args.include_archived, args.limit),
        Action::Get => get_bot(data, &bots, &args),
        Action::Update => update_bot(data, &mut bots, &args),
        Action::Archive => archive_bot(data, &mut bots, &args),
        Action::StartSession => start_session(data, &bots, &mut sessions, &args),
        Action::StopSession => stop_session(data, &mut sessions, &args),
        Action::ListSessions => list_sessions(&sessions, &args),
        Action::Send => send_between_bots(data, &bots, &mut messages, &args),
        Action::ListMessages => list_messages(&messages, &args),
    }
}

fn bot_view(entry: &BotRecord) -> Value {
    json!({
        "bot": entry.bot,
        "display_name": entry.display_name,
        "description": entry.description,
        "rules_scope": entry.rules_scope,
        "archived": entry.archived,
        "created_ms": entry.created_ms,
        "updated_ms": entry.updated_ms,
    })
}

/// 单条回读：多带 duty 全文（列表不带，避免把整份提示词塞进列表回执）。
fn bot_view_with_duty(data: &Path, entry: &BotRecord) -> Value {
    let mut view = bot_view(entry);
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "duty".into(),
            json!(read_duty(data, &entry.bot).unwrap_or_default()),
        );
    }
    view
}

/// 职责正文落盘位置：`{data}/bots/{bot}/duty.md`。
pub(crate) fn duty_path(data: &Path, bot: &str) -> PathBuf {
    data.join("bots")
        .join(duty_dir_bot(bot))
        .join("duty.md")
}

fn duty_dir_bot(bot: &str) -> &str {
    if bot == "rumi-tui" || rumi_core::protocol::is_rumi(bot) {
        rumi_core::protocol::RUMI
    } else {
        bot
    }
}

/// 读职责正文；文件缺失或全空白返回 `None`。正文原样返回，不做裁剪。
pub(crate) fn read_duty(data: &Path, bot: &str) -> Option<String> {
    let bot = bot.trim();
    // rumi 自身也算执行器身份，`valid_name` 会把它排除，这里按路径安全性判。
    if !safe_bot_dir(bot) {
        return None;
    }
    let text = std::fs::read_to_string(duty_path(data, bot)).ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// bot 名要能直接当目录名用：非空、无空白、无分隔符、不含 `..`。
fn safe_bot_dir(bot: &str) -> bool {
    !bot.is_empty()
        && !bot
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\')
        && !bot.contains("..")
}

fn write_duty(data: &Path, bot: &str, text: &str) -> Result<(), String> {
    if !safe_bot_dir(bot) {
        return Err(format!("bot 名不能当目录用：{bot}"));
    }
    let path = duty_path(data, bot);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    std::fs::write(&path, text).map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

/// 落一份 rumi 的 duty 到盘上（只在文件缺失时写）：新机器开箱就有一份可编辑的人格，
/// 已有文件一律不动，本地改动下一轮即生效。
pub(crate) fn sync_rumi_duty(data: &Path) {
    if read_duty(data, rumi_core::protocol::RUMI).is_some() {
        return;
    }
    let _ = write_duty(data, rumi_core::protocol::RUMI, EMBEDDED_RUMI_DUTY);
}

/// 执行器的开场材料：`(duty 正文, rules scope)`。
///
/// bot 没登记、也没落盘 duty 时两字段都为空——派单照常，不因为没有 bot 就失败。
/// rumi 例外：盘上没有 duty 文件时退回内嵌人格，保证本机永远有人格可用。
pub(crate) fn prompt_for(data: &Path, bot: &str) -> (String, String) {
    let bot = bot.trim();
    if bot.is_empty() {
        return (String::new(), String::new());
    }
    let scope = rules_scope_of(data, bot);
    if let Some(duty) = read_duty(data, bot) {
        return (duty, scope);
    }
    if rumi_core::protocol::is_rumi(bot) {
        return (EMBEDDED_RUMI_DUTY.to_string(), scope);
    }
    (String::new(), scope)
}

/// 派单侧的解析：rumi → rumi 自己的 bot；有 voice（设备端点 agent 名）就用它；
/// 都没有就用 runner。解析出的名字交给 `prompt_for` 取 duty 与 rules scope。
pub(crate) fn executor_prompt(
    data: &Path,
    rumi: bool,
    voice: &str,
    runner: &str,
) -> (String, String) {
    let executor = if rumi {
        rumi_core::protocol::RUMI
    } else if !voice.trim().is_empty() {
        voice.trim()
    } else {
        runner.trim()
    };
    prompt_for(data, executor)
}

/// bot 的执行器归属；bot 没登记时为空（＝全量注入，保持现状）。
pub(crate) fn rules_scope_of(data: &Path, bot: &str) -> String {
    let bot = bot.trim();
    if bot.is_empty() {
        return String::new();
    }
    load_json::<BotRecord>(&bots_path(data))
        .unwrap_or_default()
        .into_iter()
        .find(|entry| entry.bot == bot && !entry.archived)
        .map(|entry| entry.rules_scope)
        .unwrap_or_default()
}

fn normalized_scope(raw: &str) -> Result<String, String> {
    let scope = raw.trim().to_ascii_lowercase();
    if scope.chars().any(char::is_whitespace) {
        return Err("rules_scope 不能含空白（写执行器名，如 copilot）".into());
    }
    Ok(scope)
}

fn create_bot(data: &Path, bots: &mut Vec<BotRecord>, args: &Args) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "create")?;
    if bots.iter().any(|entry| entry.bot == bot) {
        return Err(format!("bot 已存在：{bot}"));
    }
    let display_name = args
        .display_name
        .clone()
        .unwrap_or_else(|| bot.clone())
        .trim()
        .to_string();
    let description = args
        .description
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    if let Some(error) = identity_error("display_name", &display_name, MAX_DISPLAY_NAME_CHARS) {
        return Err(error);
    }
    if let Some(error) = identity_error("description", &description, MAX_DESCRIPTION_CHARS) {
        return Err(error);
    }
    let rules_scope = match args.rules_scope.as_deref() {
        Some(raw) => normalized_scope(raw)?,
        None => String::new(),
    };
    if let Some(duty) = args.duty.as_deref() {
        if duty.trim().is_empty() {
            return Err("duty 不能为空（不给就不传这个字段）".into());
        }
    }
    let now = rumi_core::protocol::now_ms();
    let record = BotRecord {
        bot: bot.clone(),
        display_name,
        description,
        rules_scope,
        archived: false,
        created_ms: now,
        updated_ms: now,
    };
    if let Some(duty) = args.duty.as_deref() {
        write_duty(data, &bot, duty)?;
    }
    bots.push(record.clone());
    save_json(&bots_path(data), bots)?;
    Ok(json!({"ok":true,"bot":bot_view_with_duty(data, &record)}))
}

fn list_bots(
    bots: &[BotRecord],
    include_archived: bool,
    limit: Option<usize>,
) -> Result<Value, String> {
    let mut rows: Vec<BotRecord> = bots
        .iter()
        .filter(|entry| include_archived || !entry.archived)
        .cloned()
        .collect();
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.updated_ms));
    let capped: Vec<Value> = rows
        .iter()
        .take(limit.unwrap_or(200))
        .map(bot_view)
        .collect();
    Ok(json!({"count":capped.len(),"items":capped}))
}

fn get_bot(data: &Path, bots: &[BotRecord], args: &Args) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "get")?;
    let found = bots.iter().find(|entry| entry.bot == bot);
    match found {
        Some(entry) => Ok(json!({"bot":bot_view_with_duty(data, entry)})),
        None => Err(format!("bot 不存在：{bot}")),
    }
}

fn update_bot(data: &Path, bots: &mut [BotRecord], args: &Args) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "update")?;
    let entry = bots
        .iter_mut()
        .find(|entry| entry.bot == bot)
        .ok_or_else(|| format!("bot 不存在：{bot}"))?;
    if let Some(display_name) = &args.display_name {
        if let Some(error) = identity_error("display_name", display_name, MAX_DISPLAY_NAME_CHARS) {
            return Err(error);
        }
        entry.display_name = display_name.trim().to_string();
    }
    if let Some(description) = &args.description {
        if let Some(error) = identity_error("description", description, MAX_DESCRIPTION_CHARS) {
            return Err(error);
        }
        entry.description = description.trim().to_string();
    }
    if let Some(raw) = args.rules_scope.as_deref() {
        entry.rules_scope = normalized_scope(raw)?;
    }
    if let Some(duty) = args.duty.as_deref() {
        if duty.trim().is_empty() {
            return Err("duty 不能为空（清空职责请用 archive）".into());
        }
        write_duty(data, &bot, duty)?;
    }
    entry.updated_ms = rumi_core::protocol::now_ms();
    let updated = bot_view_with_duty(data, entry);
    save_json(&bots_path(data), bots)?;
    Ok(json!({"ok":true,"bot":updated}))
}

fn archive_bot(data: &Path, bots: &mut [BotRecord], args: &Args) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "archive")?;
    let entry = bots
        .iter_mut()
        .find(|entry| entry.bot == bot)
        .ok_or_else(|| format!("bot 不存在：{bot}"))?;
    entry.archived = true;
    entry.updated_ms = rumi_core::protocol::now_ms();
    let archived = bot_view(entry);
    save_json(&bots_path(data), bots)?;
    Ok(json!({"ok":true,"bot":archived}))
}

fn start_session(
    data: &Path,
    bots: &[BotRecord],
    sessions: &mut Vec<BotSession>,
    args: &Args,
) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "start_session")?;
    let entry = bots
        .iter()
        .find(|entry| entry.bot == bot)
        .ok_or_else(|| format!("bot 不存在：{bot}"))?;
    if entry.archived {
        return Err(format!("bot 已归档，不可启动会话：{bot}"));
    }
    let id = format!("bot-{}", rumi_core::protocol::nid());
    // task_id 不再由 start_session 设置；任务追问由用户在 Ruminations 发出。
    let session = BotSession {
        id: id.clone(),
        bot: bot.clone(),
        title: args.title.clone().unwrap_or_default().trim().to_string(),
        context: args.context.clone().unwrap_or_default().trim().to_string(),
        task_id: String::new(),
        started_ms: rumi_core::protocol::now_ms(),
        stopped_ms: None,
        status: "running".into(),
    };
    sessions.push(session.clone());
    save_json(&sessions_path(data), sessions)?;
    Ok(json!({"ok":true,"session":session}))
}

fn stop_session(data: &Path, sessions: &mut [BotSession], args: &Args) -> Result<Value, String> {
    let session_id = args
        .session_id
        .clone()
        .ok_or("stop_session 需要 session_id")?
        .trim()
        .to_string();
    if session_id.is_empty() {
        return Err("stop_session 需要 session_id".into());
    }
    let session = sessions
        .iter_mut()
        .find(|entry| entry.id == session_id)
        .ok_or_else(|| format!("session 不存在：{session_id}"))?;
    if session.status == "stopped" {
        return Ok(json!({"ok":true,"session":session}));
    }
    session.status = "stopped".into();
    session.stopped_ms = Some(rumi_core::protocol::now_ms());
    let stopped = session.clone();
    save_json(&sessions_path(data), sessions)?;
    Ok(json!({"ok":true,"session":stopped}))
}

fn list_sessions(sessions: &[BotSession], args: &Args) -> Result<Value, String> {
    let mut rows: Vec<BotSession> = sessions
        .iter()
        .filter(|entry| match args.bot.as_deref() {
            Some(bot) if !bot.trim().is_empty() => entry.bot == bot.trim(),
            _ => true,
        })
        .cloned()
        .collect();
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.started_ms));
    let limit = args.limit.unwrap_or(200);
    let rows = rows.into_iter().take(limit).collect::<Vec<_>>();
    Ok(json!({"count":rows.len(),"items":rows}))
}

fn send_between_bots(
    data: &Path,
    bots: &[BotRecord],
    messages: &mut Vec<BotMessage>,
    args: &Args,
) -> Result<Value, String> {
    let from_bot = required_bot(args.from_bot.clone(), "send.from_bot")?;
    let to_bot = required_bot(args.to_bot.clone(), "send.to_bot")?;
    ensure_bot_active(bots, &from_bot)?;
    ensure_bot_active(bots, &to_bot)?;
    let text = args
        .text
        .clone()
        .ok_or("send 需要 text")?
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("send 需要 text".into());
    }
    let msg = BotMessage {
        id: format!("msg-{}", rumi_core::protocol::nid()),
        from_bot,
        to_bot,
        text,
        // task_id 不再写入：任务相关消息不存在 bot 通道，遗留字段恒空。
        task_id: String::new(),
        session_id: String::new(),
        ts_ms: rumi_core::protocol::now_ms(),
    };
    messages.push(msg.clone());
    save_json(&messages_path(data), messages)?;
    Ok(json!({"ok":true,"message":msg}))
}

fn list_messages(messages: &[BotMessage], args: &Args) -> Result<Value, String> {
    if let Some(to_bot) = args.to_bot.as_deref() {
        let trimmed = to_bot.trim();
        if !trimmed.is_empty() && !rumi_core::protocol::valid_name(trimmed) {
            return Err("to_bot 不是有效 bot 名".into());
        }
    }
    if let Some(from_bot) = args.from_bot.as_deref() {
        let trimmed = from_bot.trim();
        if !trimmed.is_empty() && !rumi_core::protocol::valid_name(trimmed) {
            return Err("from_bot 不是有效 bot 名".into());
        }
    }
    let to_filter = args.to_bot.as_deref().map(str::trim).unwrap_or_default();
    let from_filter = args.from_bot.as_deref().map(str::trim).unwrap_or_default();
    let task_filter = args.task_id.as_deref().map(str::trim).unwrap_or_default();
    let mut rows: Vec<BotMessage> = messages
        .iter()
        .filter(|entry| to_filter.is_empty() || entry.to_bot == to_filter)
        .filter(|entry| from_filter.is_empty() || entry.from_bot == from_filter)
        .filter(|entry| task_filter.is_empty() || entry.task_id == task_filter)
        .cloned()
        .collect();
    rows.sort_by_key(|entry| std::cmp::Reverse(entry.ts_ms));
    let rows = rows
        .into_iter()
        .take(args.limit.unwrap_or(200))
        .collect::<Vec<_>>();
    Ok(json!({"count":rows.len(),"items":rows}))
}

fn ensure_bot_active(bots: &[BotRecord], bot: &str) -> Result<(), String> {
    let entry = bots
        .iter()
        .find(|entry| entry.bot == bot)
        .ok_or_else(|| format!("bot 不存在：{bot}"))?;
    if entry.archived {
        return Err(format!("bot 已归档：{bot}"));
    }
    Ok(())
}

fn required_bot(raw: Option<String>, field: &str) -> Result<String, String> {
    let bot = raw.unwrap_or_default().trim().to_string();
    if bot.is_empty() {
        return Err(format!("{field} 需要 bot"));
    }
    // 允许 rumi 自身：它的 duty 与 rules 也挂在 bot 上，只是不进 peer 列表。
    if !rumi_core::protocol::valid_runner(&bot) {
        return Err(format!("{field} 的 bot 名无效（1-24，不能含空白或 /）"));
    }
    Ok(bot)
}

fn load_json<T>(path: &Path) -> Result<Vec<T>, String>
where
    T: DeserializeOwned,
{
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("读取 {} 失败：{error}", path.display())),
    };
    let list: Vec<T> = serde_json::from_str(&text)
        .map_err(|error| format!("解析 {} 失败：{error}", path.display()))?;
    Ok(list)
}

pub(crate) fn list_active_names(data: &Path) -> Vec<String> {
    load_json::<BotRecord>(&bots_path(data))
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !entry.archived && rumi_core::protocol::valid_name(&entry.bot))
        .map(|entry| entry.bot)
        .collect()
}

/// True when this name is a configured bot that has been archived (deleted).
pub(crate) fn is_archived_name(data: &Path, name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && load_json::<BotRecord>(&bots_path(data))
            .unwrap_or_default()
            .into_iter()
            .any(|entry| entry.archived && entry.bot == name)
}

fn save_json<T>(path: &Path, rows: &[T]) -> Result<(), String>
where
    T: Serialize,
{
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(rows)
        .map_err(|error| format!("序列化 {} 失败：{error}", path.display()))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|error| format!("写入 {} 失败：{error}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| format!("替换 {} 失败：{error}", path.display()))?;
    Ok(())
}

fn bot_root(data: &Path) -> PathBuf {
    data.join("log").join("bot")
}

fn bots_path(data: &Path) -> PathBuf {
    bot_root(data).join("bots.json")
}

fn sessions_path(data: &Path) -> PathBuf {
    bot_root(data).join("sessions.json")
}

fn messages_path(data: &Path) -> PathBuf {
    bot_root(data).join("messages.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rumi-bot-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// duty 正文按原文落盘 `bots/{bot}/duty.md`，get 回读逐字一致，过 5KB 不截断。
    #[test]
    fn duty_and_rules_scope_round_trip_verbatim() {
        let data = temp_dir("duty-round-trip");
        let duty = format!(
            "# copilot\n{}\n",
            "改代码走 .worktrees/，一条 commit 推 main。\n".repeat(400)
        );
        assert!(duty.len() > 5 * 1024, "样本要过 5KB：{}", duty.len());
        execute(
            &data,
            &json!({"action":"create","bot":"copilot","rules_scope":"Copilot","duty":duty}),
            None,
        )
        .expect("建 bot");
        let got = execute(&data, &json!({"action":"get","bot":"copilot"}), None).expect("读 bot");
        assert_eq!(got["bot"]["rules_scope"], "copilot", "scope 落小写");
        assert_eq!(got["bot"]["duty"], duty, "duty 回读要逐字一致");
        assert_eq!(
            std::fs::read_to_string(duty_path(&data, "copilot")).expect("读落盘 duty"),
            duty,
            "duty 落盘在 bots/{{bot}}/duty.md"
        );
        let changed = "新职责：只改 rumi 自身 src/。";
        execute(
            &data,
            &json!({"action":"update","bot":"copilot","rules_scope":"runner","duty":changed}),
            None,
        )
        .expect("改 bot");
        let got = execute(&data, &json!({"action":"get","bot":"copilot"}), None).expect("读 bot");
        assert_eq!(got["bot"]["duty"], changed);
        assert_eq!(got["bot"]["rules_scope"], "runner");
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 两个 bot 的开场材料各自不同；没登记的 bot 两字段为空，调用本身不报错。
    #[test]
    fn prompt_for_each_bot_and_unknown_bot_is_empty() {
        let data = temp_dir("prompt-for");
        execute(
            &data,
            &json!({"action":"create","bot":"copilot","duty":"代码职责","rules_scope":"copilot"}),
            None,
        )
        .expect("建 copilot");
        execute(
            &data,
            &json!({"action":"create","bot":"aide","duty":"资产职责","rules_scope":"aide"}),
            None,
        )
        .expect("建 aide");
        assert_eq!(
            prompt_for(&data, "copilot"),
            ("代码职责".to_string(), "copilot".to_string())
        );
        assert_eq!(
            prompt_for(&data, "aide"),
            ("资产职责".to_string(), "aide".to_string())
        );
        assert_eq!(
            prompt_for(&data, "nobody"),
            (String::new(), String::new()),
            "没有 bot 时两字段留空，派单不失败"
        );
        let (duty, scope) = prompt_for(&data, rumi_core::protocol::RUMI);
        assert_eq!(duty, EMBEDDED_RUMI_DUTY, "盘上没有 duty 时退回内嵌人格");
        assert!(scope.is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn prompt_for_rumi_tui_uses_rumi_duty_file() {
        let data = temp_dir("rumi-tui-duty-alias");
        let duty = "# rumi\n盘上人格\n";
        let path = duty_path(&data, rumi_core::protocol::RUMI);
        std::fs::create_dir_all(path.parent().expect("有父目录")).expect("建目录");
        std::fs::write(&path, duty).expect("写 rumi duty");
        let (got, _) = prompt_for(&data, "rumi-tui");
        assert_eq!(got, duty, "rumi-tui 应读取 bots/rumi/duty.md");
        assert!(!got.is_empty(), "duty 不应为空");
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 派单解析：不同执行器给出各自不同的 duty／scope，没有 bot 时两字段为空。
    #[test]
    fn executor_prompt_differs_per_executor() {
        let data = temp_dir("executor-prompt");
        execute(
            &data,
            &json!({"action":"create","bot":"copilot","duty":"代码职责","rules_scope":"copilot"}),
            None,
        )
        .expect("建 copilot");
        execute(
            &data,
            &json!({"action":"create","bot":"aide","duty":"资产职责","rules_scope":"aide"}),
            None,
        )
        .expect("建 aide");
        let copilot = executor_prompt(&data, false, "copilot", "mac");
        let aide = executor_prompt(&data, false, "aide", "mac");
        assert_eq!(copilot, ("代码职责".to_string(), "copilot".to_string()));
        assert_eq!(aide, ("资产职责".to_string(), "aide".to_string()));
        assert_ne!(copilot, aide, "两个执行器的开场材料必须不同");
        // 只有 runner、没有 voice 且 runner 不是 bot：两字段留空，派单照常。
        assert_eq!(
            executor_prompt(&data, false, "", "mac/briefguodeMac-Studio/mac"),
            (String::new(), String::new())
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 盘上 `bots/rumi/duty.md` 优先于内嵌；改盘即生效，不需要重编译。
    #[test]
    fn rumi_duty_prefers_disk_file() {
        let data = temp_dir("rumi-disk");
        assert_eq!(
            prompt_for(&data, rumi_core::protocol::RUMI).0,
            EMBEDDED_RUMI_DUTY
        );
        write_duty(&data, rumi_core::protocol::RUMI, "# rumi\n盘上人格\n").expect("写盘 duty");
        assert_eq!(
            prompt_for(&data, rumi_core::protocol::RUMI).0,
            "# rumi\n盘上人格\n"
        );
        let _ = std::fs::remove_dir_all(&data);
    }
}
