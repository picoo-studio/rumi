use std::borrow::Cow;
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::Tool;
use crate::prompts::duty::EMBEDDED_RUMI_DUTY;
use crate::prompts::tools::bot as prompt;

pub struct Bot;

/// bot 身份只存短文本；可复用的知识进 `rumi_note` 笔记，不塞进 bot 记录。
/// duty 正文不进 `bots.json`，落盘 `{data}/bots/{bot}/duty.md`：它是执行器提示词
/// 本体的全文，体量按提示词算，不受身份短文本上限约束。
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
    /// 执行器归属：只给写了同值 scope（或没写 scope）的 R- 笔记进开场。
    #[serde(default)]
    rules_scope: Option<String>,
    /// 职责正文全文；落盘 `bots/{bot}/duty.md`，不进 `bots.json`。
    #[serde(default)]
    duty: Option<String>,
    #[serde(default)]
    include_archived: bool,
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
}

impl Action {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "create" => Ok(Self::Create),
            "list" => Ok(Self::List),
            "get" => Ok(Self::Get),
            "update" => Ok(Self::Update),
            "archive" => Ok(Self::Archive),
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
    /// 执行器规则范围；空时使用运行配置或执行器名。
    rules_scope: String,
    /// Operator-managed headless JSON-RPC command. The model cannot set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<PathBuf>,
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
            command: None,
            archived: false,
            created_ms: 0,
            updated_ms: 0,
        }
    }
}

impl Tool for Bot {
    fn name(&self) -> &'static str {
        "rumi_bot"
    }

    fn description(&self) -> &'static str {
        prompt::DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["create","list","get","update","archive"]},
                "bot":{"type":"string","description":prompt::NAME},
                "display_name":{"type":"string"},
                "description":{"type":"string"},
                "rules_scope":{"type":"string","description":prompt::RULES_SCOPE},
                "duty":{"type":"string","description":prompt::DUTY},
                "include_archived":{"type":"boolean","description":prompt::INCLUDE_ARCHIVED},
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":prompt::LIMIT}
            },
            "required":["action"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let data = crate::data_dir_or_default();
        execute(&data, args)
    }
}

fn execute(data: &Path, args: &Value) -> Result<Value, String> {
    let args: Args = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_bot 参数无效：{error}"))?;
    let action = Action::parse(&args.action)?;
    let mut bots: Vec<BotRecord> = load_json(&bots_path(data))?;
    match action {
        Action::Create => create_bot(data, &mut bots, &args),
        Action::List => list_bots(&bots, args.include_archived, args.limit),
        Action::Get => get_bot(data, &bots, &args),
        Action::Update => update_bot(data, &mut bots, &args),
        Action::Archive => archive_bot(data, &mut bots, &args),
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
    data.join("bots").join(duty_dir_bot(bot)).join("duty.md")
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
    match load_duty(data, bot) {
        Ok(duty) => duty,
        Err(error) => {
            crate::log_err(data, &error);
            None
        }
    }
}

fn load_duty(data: &Path, bot: &str) -> Result<Option<String>, String> {
    let bot = bot.trim();
    // rumi 自身也算执行器身份，`valid_name` 会把它排除，这里按路径安全性判。
    if !safe_bot_dir(bot) {
        return Ok(None);
    }
    let path = duty_path(data, bot);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok((!text.trim().is_empty()).then_some(text)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(&path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!(
            "无法读取执行器 {bot} 的职责 {}：{error}",
            path.display()
        )),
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
    for entry in [
        data.join("bots").as_path(),
        path.parent().expect("duty has a bot directory"),
        path.as_path(),
    ] {
        match std::fs::symlink_metadata(entry) {
            Ok(meta) if meta.is_symlink() => {
                return Err(format!(
                    "职责由软链管理，请修改来源，不通过 rumi_bot 写入（{}）",
                    entry.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("无法检查 {}：{error}", entry.display())),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    std::fs::write(&path, text).map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

pub(crate) fn sync_duties(data: &Path) {
    #[cfg(unix)]
    if let Some(repo) = repository_root_for_duties() {
        if let Err(error) = link_rumi_duty(data, &repo) {
            crate::log_err(data, &format!("同步主仓 Rumi 职责失败：{error}"));
        }
    }
    if read_duty(data, rumi_core::protocol::RUMI).is_none() {
        if let Err(error) = write_duty(data, rumi_core::protocol::RUMI, EMBEDDED_RUMI_DUTY) {
            crate::log_err(data, &format!("初始化 Rumi 职责失败：{error}"));
        }
    }
}

#[cfg(unix)]
fn repository_root_for_duties() -> Option<PathBuf> {
    let has_duties = |repo: &PathBuf| {
        repo.join(crate::prompts::duty::RUMI_DUTY_PATH).is_file()
            && std::fs::read_to_string(repo.join("Cargo.toml"))
                .is_ok_and(|manifest| manifest.lines().any(|line| line == "name = \"rumi\""))
    };
    crate::client::device::primary_repo(Path::new(env!("CARGO_MANIFEST_DIR")))
        .ok()
        .filter(has_duties)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .as_deref()
                .map(crate::client::device::resolved_update_repo)
                .filter(has_duties)
        })
}

#[cfg(unix)]
fn link_rumi_duty(data: &Path, repo: &Path) -> std::io::Result<()> {
    use std::fs;
    let repo = fs::canonicalize(repo)?;
    let from = repo.join(crate::prompts::duty::RUMI_DUTY_PATH);
    let to = duty_path(data, rumi_core::protocol::RUMI);
    if to == from {
        return Ok(());
    }
    if !fs::symlink_metadata(&from)?.is_file() {
        return Err(std::io::Error::other("主仓职责不是普通文件"));
    }
    ensure_local_directory(&data.join("bots"))?;
    ensure_local_directory(to.parent().expect("duty has a bot directory"))?;
    link_duty_file(&from, &to, &repo.join("bots/rumi/duty.md"))
}

#[cfg(unix)]
fn ensure_local_directory(path: &Path) -> std::io::Result<()> {
    use std::{fs, io};
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::other("已存在非普通目录，未覆盖")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn link_duty_file(from: &Path, to: &Path, legacy: &Path) -> std::io::Result<()> {
    use std::{fs, io, os::unix::fs::symlink};
    let backup = match fs::symlink_metadata(to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return symlink(from, to),
        Err(error) => return Err(error),
        Ok(meta) if meta.is_symlink() => {
            let target = fs::read_link(to)?;
            if target == from || fs::canonicalize(to).is_ok_and(|path| path == from) {
                return Ok(());
            }
            if target != legacy {
                return Err(io::Error::other("已有指向其他位置的软链，未覆盖"));
            }
            false
        }
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(io::Error::other("已有其他类型或指向其他位置，未覆盖")),
    };
    let id = rumi_core::protocol::nid();
    let staged = to.with_file_name(format!(".duty.md.link-{id}"));
    symlink(from, &staged)?;
    let result = if backup {
        fs::hard_link(to, to.with_file_name(format!("duty.md.local-{id}.bak")))
    } else {
        Ok(())
    }
    .and_then(|()| fs::rename(&staged, to));
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

pub(crate) fn attach_duty<'a>(duty: &str, prompt: &'a str) -> Cow<'a, str> {
    crate::prompts::duty::attach_duty(duty, prompt)
}

/// 执行器的开场材料：`(duty 正文, rules scope)`。
///
/// 外部执行器的职责来自本地配置，不从仓库推断身份。
pub(crate) fn prompt_for(data: &Path, bot: &str) -> (String, String) {
    let scope = rules_scope_of(data, bot);
    crate::prompts::duty::prompt_for(bot, scope, read_duty(data, bot))
}

/// 派单侧的解析：rumi → rumi 自己的 bot；有 voice（设备端点 agent 名）就用它；
/// 都没有就用 runner。解析出的名字交给 `prompt_for` 取 duty 与 rules scope。
pub(crate) fn executor_prompt(
    data: &Path,
    rumi: bool,
    voice: &str,
    runner: &str,
) -> Result<(String, String), String> {
    let executor = crate::prompts::duty::executor_name(rumi, voice, runner);
    let scope = rules_scope_of(data, &executor);
    Ok(crate::prompts::duty::prompt_for(
        &executor,
        scope,
        load_duty(data, &executor)?,
    ))
}

/// 返回 bot 显式设置的规则范围，未配置时为空。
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
        return Err("rules_scope 不能含空白".into());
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
        command: None,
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

pub(crate) fn execution_command(data: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    let command = load_json::<BotRecord>(&bots_path(data))?
        .into_iter()
        .find(|entry| !entry.archived && entry.bot == name.trim())
        .and_then(|entry| entry.command);
    if let Some(path) = command.as_deref() {
        if !path.is_absolute() && path.file_name() != Some(path.as_os_str()) {
            return Err(format!("执行器 {name} 的 command 须为 PATH 裸名或绝对路径"));
        }
    }
    Ok(command)
}

pub(crate) fn is_defined_executor(data: &Path, name: &str) -> bool {
    rumi_core::protocol::valid_name(name) && list_active_names(data).iter().any(|bot| bot == name)
}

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

    #[test]
    fn retired_bot_actions_reject_without_touching_legacy_files() {
        let data = temp_dir("retired-actions");
        let root = bot_root(&data);
        std::fs::create_dir_all(&root).unwrap();
        let old_files = ["sessions.json", "messages.json"];
        for file in old_files {
            std::fs::write(root.join(file), "legacy content").unwrap();
        }
        for action in [
            "start_session",
            "stop_session",
            "list_sessions",
            "send",
            "list_messages",
        ] {
            assert!(execute(&data, &json!({"action":action,"bot":"workerone"}))
                .unwrap_err()
                .contains(action));
        }
        for file in old_files {
            assert_eq!(
                std::fs::read_to_string(root.join(file)).unwrap(),
                "legacy content"
            );
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// duty 正文按原文落盘 `bots/{bot}/duty.md`，get 回读逐字一致，过 5KB 不截断。
    #[test]
    fn duty_and_rules_scope_round_trip_verbatim() {
        let data = temp_dir("duty-round-trip");
        let duty = format!(
            "# workerone\n{}\n",
            "改代码走 .worktrees/，一条 commit 推 main。\n".repeat(400)
        );
        assert!(duty.len() > 5 * 1024, "样本要过 5KB：{}", duty.len());
        execute(
            &data,
            &json!({"action":"create","bot":"workerone","rules_scope":"Workerone","duty":duty}),
        )
        .expect("建 bot");
        let got = execute(&data, &json!({"action":"get","bot":"workerone"})).expect("读 bot");
        assert_eq!(got["bot"]["rules_scope"], "workerone", "scope 落小写");
        assert_eq!(got["bot"]["duty"], duty, "duty 回读要逐字一致");
        assert_eq!(
            std::fs::read_to_string(duty_path(&data, "workerone")).expect("读落盘 duty"),
            duty,
            "duty 落盘在 bots/{{bot}}/duty.md"
        );
        let changed = "新职责：只改 rumi 自身 src/。";
        execute(
            &data,
            &json!({"action":"update","bot":"workerone","rules_scope":"runner","duty":changed}),
        )
        .expect("改 bot");
        let got = execute(&data, &json!({"action":"get","bot":"workerone"})).expect("读 bot");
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
            &json!({"action":"create","bot":"workerone","duty":"代码职责","rules_scope":"workerone"}),
        )
        .expect("建 workerone");
        execute(
            &data,
            &json!({"action":"create","bot":"workertwo","duty":"资产职责","rules_scope":"workertwo"}),
        )
        .expect("建 workertwo");
        assert_eq!(
            prompt_for(&data, "workerone"),
            ("代码职责".to_string(), "workerone".to_string())
        );
        assert_eq!(
            prompt_for(&data, "workertwo"),
            ("资产职责".to_string(), "workertwo".to_string())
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
            &json!({"action":"create","bot":"workerone","duty":"代码职责","rules_scope":"workerone"}),
        )
        .expect("建 workerone");
        execute(
            &data,
            &json!({"action":"create","bot":"workertwo","duty":"资产职责","rules_scope":"workertwo"}),
        )
        .expect("建 workertwo");
        let workerone = executor_prompt(&data, false, "workerone", "mac").unwrap();
        let workertwo = executor_prompt(&data, false, "workertwo", "mac").unwrap();
        assert_eq!(workerone, ("代码职责".to_string(), "workerone".to_string()));
        assert_eq!(workertwo, ("资产职责".to_string(), "workertwo".to_string()));
        assert_eq!(
            executor_prompt(&data, false, "", "*/test-device/workerone").unwrap(),
            workerone,
            "qualified runners still have a bot even without an execution voice"
        );
        assert_ne!(workerone, workertwo, "两个执行器的开场材料必须不同");
        // 只有 runner、没有 voice 且 runner 不是 bot：两字段留空，派单照常。
        assert_eq!(
            executor_prompt(&data, false, "", "mac/briefguodeMac-Studio/mac").unwrap(),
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

    #[cfg(unix)]
    #[test]
    fn repository_sync_only_initializes_rumis_own_duty() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let fixture = temp_dir("link-repository-duties");
        let data = fixture.join("data");
        let repo = fixture.join("repo");
        let source = repo.join(crate::prompts::duty::RUMI_DUTY_PATH);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "Rumi 职责").unwrap();
        let templates = source.parent().unwrap().parent().unwrap();
        for name in ["custom", "unregistered"] {
            let dir = templates.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("duty.md"), "仓库模板").unwrap();
        }
        write_duty(&data, "custom", "自定义职责").unwrap();
        let legacy = duty_path(&data, rumi_core::protocol::RUMI);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        symlink(
            fs::canonicalize(&repo).unwrap().join("bots/rumi/duty.md"),
            &legacy,
        )
        .unwrap();
        assert!(!legacy.exists());
        link_rumi_duty(&data, &repo).unwrap();
        link_rumi_duty(&data, &repo).unwrap();
        assert_eq!(
            fs::read_link(legacy).unwrap(),
            fs::canonicalize(&source).unwrap()
        );
        assert_eq!(read_duty(&data, "custom").as_deref(), Some("自定义职责"));
        assert!(!duty_path(&data, "unregistered").exists());
        assert!(prompt_for(&data, "unregistered").0.is_empty());
        assert!(list_active_names(&data).is_empty());
        let external_duty = duty_path(&data, "external-worker");
        fs::create_dir_all(external_duty.parent().unwrap()).unwrap();
        symlink(templates.join("removed/duty.md"), external_duty).unwrap();
        assert!(executor_prompt(&data, false, "external-worker", "").is_err());
        fs::remove_dir_all(&fixture).unwrap();
    }

    #[test]
    fn operator_command_is_only_loaded_for_an_active_exact_identity() {
        let data = temp_dir("operator-command");
        let path = bots_path(&data);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            r#"[
                {"bot":"worker","command":"worker-bin"},
                {"bot":"archived","command":"worker-bin","archived":true},
                {"bot":"invalid","command":"relative/path"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            execution_command(&data, "worker").unwrap(),
            Some(PathBuf::from("worker-bin"))
        );
        for name in ["archived", "unregistered", "WORKER"] {
            assert!(execution_command(&data, name).unwrap().is_none());
        }
        assert!(execution_command(&data, "invalid").is_err());
        std::fs::remove_dir_all(data).unwrap();
    }
}
