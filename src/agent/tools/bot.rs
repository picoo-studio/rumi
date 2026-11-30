use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::Tool;

pub struct Bot;

/// bot 身份只存短文本；可复用的知识进 `rumi_note` 笔记，不塞进 bot 记录。
const MAX_DISPLAY_NAME_CHARS: usize = 40;
const MAX_DESCRIPTION_CHARS: usize = 200;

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
        "管理已配置的 bot 身份、普通会话和 bot 间消息：create/list/get/update/archive、start_session/stop_session/list_sessions、send/list_messages。start_session 只打开普通会话。send 仅用于非任务会话中的 bot 间通知；任务会话中拒绝发送。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["create","list","get","update","archive","start_session","stop_session","list_sessions","send","list_messages"]},
                "bot":{"type":"string","description":"bot 名（1-24，不含空白和 /）"},
                "display_name":{"type":"string"},
                "description":{"type":"string"},
                "include_archived":{"type":"boolean","description":"list 是否包含已归档 bot"},
                "session_id":{"type":"string","description":"会话 ID（stop_session）"},
                "title":{"type":"string","description":"会话标题（start_session）"},
                "context":{"type":"string","description":"会话上下文摘要（start_session）"},
                "task_id":{"type":"string","description":"list_messages 过滤（遗留记录）；start_session/send 不再接受"},
                "from_bot":{"type":"string","description":"发送方 bot（send/list_messages）"},
                "to_bot":{"type":"string","description":"接收方 bot（send/list_messages）"},
                "text":{"type":"string","description":"消息正文（send）"},
                "limit":{"type":"integer","minimum":1,"maximum":200}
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
        Action::Get => get_bot(&bots, &args),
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
        "archived": entry.archived,
        "created_ms": entry.created_ms,
        "updated_ms": entry.updated_ms,
    })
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
    let now = rumi_core::protocol::now_ms();
    let record = BotRecord {
        bot: bot.clone(),
        display_name,
        description,
        archived: false,
        created_ms: now,
        updated_ms: now,
    };
    bots.push(record.clone());
    save_json(&bots_path(data), bots)?;
    Ok(json!({"ok":true,"bot":bot_view(&record)}))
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

fn get_bot(bots: &[BotRecord], args: &Args) -> Result<Value, String> {
    let bot = required_bot(args.bot.clone(), "get")?;
    let found = bots.iter().find(|entry| entry.bot == bot);
    match found {
        Some(entry) => Ok(json!({"bot":bot_view(entry)})),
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
    entry.updated_ms = rumi_core::protocol::now_ms();
    let updated = bot_view(entry);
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
    if !rumi_core::protocol::valid_name(&bot) {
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

    #[test]
    fn create_and_get_bot() {
        let root = temp_data_dir("create-get");
        let created = execute(
            &root,
            &json!({"action":"create","bot":"buffet"}),
            None,
        )
        .unwrap();
        assert_eq!(created["ok"], true);
        let got = execute(&root, &json!({"action":"get","bot":"buffet"}), None).unwrap();
        assert_eq!(got["bot"]["bot"], "buffet");
        assert!(got["bot"].get("memory").is_none());
    }

    #[test]
    fn memory_actions_and_fields_are_rejected() {
        let root = temp_data_dir("no-memory");
        execute(&root, &json!({"action":"create","bot":"buffet"}), None).unwrap();
        let err = execute(
            &root,
            &json!({"action":"set_memory","bot":"buffet","memory":"rule"}),
            None,
        )
        .unwrap_err();
        assert!(err.contains("未知 action"), "{err}");
        let err = execute(
            &root,
            &json!({"action":"create","bot":"other","memory":"rule"}),
            None,
        )
        .unwrap_err();
        assert!(err.contains("rumi_bot 参数无效"), "{err}");
    }

    #[test]
    fn overlong_identity_text_is_rejected() {
        let root = temp_data_dir("identity-cap");
        let over = "很".repeat(MAX_DESCRIPTION_CHARS + 1);
        let error = execute(
            &root,
            &json!({"action":"create","bot":"buffet","description":over}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("rumi_note"), "{error}");
        execute(&root, &json!({"action":"create","bot":"buffet"}), None).unwrap();
        let too_long_name = "很".repeat(MAX_DISPLAY_NAME_CHARS + 1);
        let error = execute(
            &root,
            &json!({"action":"update","bot":"buffet","display_name":too_long_name}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("display_name"), "{error}");
        let at_limit = "很".repeat(MAX_DISPLAY_NAME_CHARS);
        let ok = execute(
            &root,
            &json!({"action":"update","bot":"buffet","display_name":at_limit}),
            None,
        )
        .unwrap();
        assert_eq!(ok["bot"]["display_name"], at_limit);
    }

    #[test]
    fn legacy_bot_record_memory_field_is_ignored() {
        let root = temp_data_dir("legacy-memory");
        std::fs::create_dir_all(bot_root(&root)).unwrap();
        std::fs::write(
            bots_path(&root),
            r#"[{"bot":"buffet","memory":"旧记忆全文","archived":false}]"#,
        )
        .unwrap();
        let got = execute(&root, &json!({"action":"get","bot":"buffet"}), None).unwrap();
        assert_eq!(got["bot"]["bot"], "buffet");
        assert!(got["bot"].get("memory").is_none());
    }

    #[test]
    fn send_requires_existing_non_archived_bots() {
        let root = temp_data_dir("send-check");
        execute(&root, &json!({"action":"create","bot":"alpha"}), None).unwrap();
        execute(&root, &json!({"action":"create","bot":"beta"}), None).unwrap();
        execute(&root, &json!({"action":"archive","bot":"beta"}), None).unwrap();
        let error = execute(
            &root,
            &json!({"action":"send","from_bot":"alpha","to_bot":"beta","text":"hello"}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("已归档"));
    }

    #[test]
    fn send_refused_in_task_session_and_rejects_task_id() {
        let root = temp_data_dir("send-task-guard");
        execute(&root, &json!({"action":"create","bot":"alpha"}), None).unwrap();
        execute(&root, &json!({"action":"create","bot":"beta"}), None).unwrap();

        let err = execute(
            &root,
            &json!({"action":"send","from_bot":"alpha","to_bot":"beta","text":"hi"}),
            Some("task-1"),
        )
        .unwrap_err();
        assert!(err.contains("rumi_task.handoff"));

        let err = execute(
            &root,
            &json!({"action":"send","from_bot":"alpha","to_bot":"beta","text":"hi","task_id":"task-1"}),
            None,
        )
        .unwrap_err();
        assert!(err.contains("不再接受 task_id"));

        let err = execute(
            &root,
            &json!({"action":"start_session","bot":"alpha","task_id":"task-1"}),
            None,
        )
        .unwrap_err();
        assert!(err.contains("不再接受 task_id"));
    }

    #[test]
    fn session_start_and_stop() {
        let root = temp_data_dir("session-start-stop");
        execute(&root, &json!({"action":"create","bot":"chef"}), None).unwrap();
        let started = execute(
            &root,
            &json!({"action":"start_session","bot":"chef","title":"prep"}),
            None,
        )
        .unwrap();
        let id = started["session"]["id"].as_str().unwrap().to_string();
        let stopped = execute(
            &root,
            &json!({"action":"stop_session","session_id":id}),
            None,
        )
        .unwrap();
        assert_eq!(stopped["session"]["status"], "stopped");
    }

    #[test]
    fn tool_rejects_invalid_bot_name() {
        let root = temp_data_dir("invalid-name");
        let error = execute(
            &root,
            &json!({"action":"create","bot":"invalid/name"}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("bot 名无效"));
    }

    fn temp_data_dir(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("rumi-tool-{}-{}", name, rumi_core::protocol::nid()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        root
    }
}
