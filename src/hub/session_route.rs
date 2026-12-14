use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

use rig_core::tool::content_hash;
use rig_tools::workspace::{Local, Workspace};
use rumi_core::protocol::Scope;
use serde_json::{json, Value};

use crate::agent::tools::executor_read::{self, CopilotList, ExecutorTask, TaskLookup};
use crate::integrations::aide::channel::Action as AideAction;
use crate::ledger::task::TaskRecord;

const COMMAND_PREFIX: &str = "!rumi ";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Direct<'a> {
    Task(&'a str),
    AideSessions,
    CopilotTasks,
    Replace(&'a str),
    Aide(AideCommand, &'a str),
    Script(&'a str),
    Invalid,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Grants {
    pub(super) can_edit: bool,
    pub(super) workspace_owner: bool,
}

pub(super) fn direct(text: &str) -> Option<Direct<'_>> {
    let text = text.trim_start();
    if let Some(args) = text
        .strip_prefix("/aide ")
        .or_else(|| (text == "/aide").then_some(""))
    {
        return Some(parse_aide(args));
    }
    if text == "!rumi" {
        return Some(Direct::Invalid);
    }
    let command = text.strip_prefix(COMMAND_PREFIX)?;
    let (name, args) = command.split_once(' ').unwrap_or((command, ""));
    Some(match name {
        "aide-sessions" if args.is_empty() => Direct::AideSessions,
        "copilot-tasks" if args.is_empty() => Direct::CopilotTasks,
        "task" if !args.is_empty() && !args.contains(char::is_whitespace) => Direct::Task(args),
        "run-read" => Direct::Script(args),
        "replace" => Direct::Replace(args),
        "aide-reply" => Direct::Aide(AideCommand::Send, args),
        "aide" => parse_aide(args),
        _ => Direct::Invalid,
    })
}

fn parse_aide(args: &str) -> Direct<'_> {
    let args = args.trim_start();
    let (action, args) = args.split_once(' ').unwrap_or((args, ""));
    Direct::Aide(AideCommand::parse(action), args)
}

pub(super) fn replayable_text(text: &str) -> Option<&str> {
    rumi_core::protocol::replayed_text(text).filter(|body| direct(body).is_none())
}

#[derive(Clone)]
pub(super) struct AideIntent {
    target: String,
    current: String,
    history: Vec<String>,
}

pub(super) struct AideReply {
    target: String,
    text: String,
}

impl AideReply {
    pub(super) fn into_command(self) -> String {
        format!("!rumi aide send {} {}", self.target, self.text)
    }
}

pub(super) fn aide_chat_text(text: &str) -> Option<String> {
    let Direct::Aide(AideCommand::Send, args) = direct(text)? else {
        return None;
    };
    let (id, body) = aide_message_parts(args)?;
    Some(format!("AIDE 回复 · {id}\n{body}"))
}

fn aide_message_parts(args: &str) -> Option<(&str, &str)> {
    let (id, text) = args.trim_start().split_once(char::is_whitespace)?;
    (crate::integrations::aide::is_session_id(id) && !text.trim().is_empty()).then_some((id, text))
}

fn aide_targets(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|id| crate::integrations::aide::is_session_id(id))
        .collect()
}

impl AideIntent {
    pub(super) fn new(current: &str, history: Vec<&str>) -> Option<Self> {
        if current.trim_start().starts_with('↩') || current.chars().count() > 4_000 {
            return None;
        }
        let current_targets = aide_targets(current);
        let targets = if current_targets.is_empty() {
            history
                .iter()
                .map(|line| aide_targets(line))
                .find(|targets| !targets.is_empty())?
        } else {
            current_targets
        };
        if targets.len() != 1 {
            return None;
        }
        Some(Self {
            target: (*targets.first()?).to_owned(),
            current: current.to_owned(),
            history: history
                .into_iter()
                .map(|line| crate::clip_head(line, 2_000))
                .collect(),
        })
    }

    pub(super) async fn classify(self, data: &Path) -> Result<Option<AideReply>, String> {
        #[derive(serde::Deserialize)]
        #[serde(tag = "intent", rename_all = "snake_case", deny_unknown_fields)]
        enum Reply {
            None,
            Send { text: String },
        }
        let prompt = json!({
            "current": self.current,
            "target": self.target,
            "history": self.history,
        })
        .to_string();
        let output = crate::agent::llm::complete_session_once(
            data,
            crate::prompts::system::AIDE_REPLY_INTENT,
            &prompt,
        )
        .await?;
        let Some(output) = output else {
            return Ok(None);
        };
        match serde_json::from_str::<Reply>(&output)
            .map_err(|_| "模型未返回有效的 AIDE 发送意图")?
        {
            Reply::None => Ok(None),
            Reply::Send { text } if !text.trim().is_empty() && text.chars().count() <= 2_000 => {
                Ok(Some(AideReply {
                    target: self.target,
                    text,
                }))
            }
            Reply::Send { .. } => Err("AIDE 代发正文为空或超过 2000 字".into()),
        }
    }
}

impl Direct<'_> {
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Task(_) => "show",
            Self::AideSessions => "list",
            Self::CopilotTasks => "copilot_sessions",
            Self::Replace(_) => "edit",
            Self::Aide(command, _) => command.operation(),
            Self::Script(_) => "script",
            Self::Invalid => "invalid_command",
        }
    }

    pub(super) fn is_write(&self) -> bool {
        matches!(self, Self::Replace(_))
            || matches!(self, Self::Aide(command, _) if command.is_write())
    }

    pub(super) fn private_chat(&self) -> bool {
        matches!(self, Self::Aide(_, _))
    }

    pub(super) async fn run(
        &self,
        data: &Path,
        scope: Scope,
        asker: &str,
        task_lookup: Option<TaskLookup>,
        grants: Grants,
        workspace: &Path,
    ) -> Result<String, String> {
        let access = || {
            executor_read::Access::for_session(scope, asker)
                .map(|access| access.with_task_lookup(task_lookup))
                .ok_or("会话身份不可用，未读取")
        };
        match self {
            Self::Task(id) => Ok(render_task(&executor_read::read_session_task(
                data,
                &access()?,
                id,
            )?)),
            Self::AideSessions | Self::CopilotTasks => {
                let channel = if matches!(self, Self::AideSessions) {
                    "aide"
                } else {
                    "copilot"
                };
                let args = json!({"action": "list", "channel": channel});
                let result = executor_read::call_from(data, &access()?, &args).await?;
                match self {
                    Self::AideSessions => render_aide(&result),
                    _ => serde_json::from_value(result)
                        .map(render_copilot)
                        .map_err(|error| format!("Copilot 查询结果无效：{error}")),
                }
            }
            Self::Replace(args) => {
                use crate::security::perm::{self, Lane};
                if scope != Scope::Dm || !grants.can_edit {
                    return Err("直接替换只接受有编辑授权的私信".into());
                }
                let policy = perm::load(Some(data), Lane::Session);
                if let Some(reason) =
                    perm::reply(&policy, &json!({"toolName": "edit"})).denial
                {
                    return Err(reason);
                }
                replace_file(workspace, data, args)
            }
            Self::Aide(command, args) => {
                if scope != Scope::Dm {
                    return Err("AIDE 命令需要私信路由；请从 Rumi 对话框直接发送".into());
                }
                if command.is_write() && !grants.workspace_owner {
                    return Err("AIDE 写入只允许工作区主人".into());
                }
                if !command.is_write() && *command != AideCommand::Help {
                    executor_read::ensure_session_read_allowed(data)?;
                }
                command.run(args, data, workspace).await
            }
            Self::Script(name) => {
                if scope != Scope::Dm || !grants.workspace_owner {
                    return Err("只读脚本仅可由工作空间主人在私信中查询".into());
                }
                executor_read::ensure_session_read_allowed(data)?;
                crate::integrations::read_script::run(data, name).await
            }
            Self::Invalid => Err(
                "未知命令或参数格式错误。!rumi 支持 task、aide、aide-sessions、copilot-tasks、run-read、replace。".into(),
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AideCommand {
    Help,
    Invalid,
    List,
    Create,
    Get,
    History,
    Send,
    SendJson,
    Answer,
    Stop,
    Upload,
}

const AIDE_HELP: &str = "AIDE 会话命令（加前缀 /aide，也支持 !rumi aide）：\n\
list [页 [条数]] · create <标题> · get <SES_ID> [since]\n\
history <SES_ID> [页 [条数]] · send <SES_ID> <原文> · answer <SES_ID> <回答>\n\
stop <SES_ID> · upload <Hub 工作区相对路径> · send-json <JSON 附件与文本>";

impl AideCommand {
    fn parse(name: &str) -> Self {
        match name {
            "" | "help" => Self::Help,
            "list" => Self::List,
            "create" => Self::Create,
            "get" => Self::Get,
            "history" => Self::History,
            "send" => Self::Send,
            "send-json" => Self::SendJson,
            "answer" => Self::Answer,
            "stop" => Self::Stop,
            "upload" => Self::Upload,
            _ => Self::Invalid,
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Help | Self::Invalid => "aide_help",
            Self::List => "aide_list",
            Self::Create => "aide_create",
            Self::Get => "aide_get",
            Self::History => "aide_history",
            Self::Send | Self::SendJson => "aide_reply",
            Self::Answer => "aide_answer",
            Self::Stop => "aide_stop",
            Self::Upload => "aide_upload",
        }
    }

    fn is_write(self) -> bool {
        matches!(
            self,
            Self::Create | Self::Send | Self::SendJson | Self::Answer | Self::Stop | Self::Upload
        )
    }

    fn arguments(self, args: &str) -> Result<AideAction, String> {
        use crate::integrations::aide::is_session_id;

        let invalid = || format!("AIDE 参数格式错误。\n{AIDE_HELP}");
        let mut words = args.split_whitespace();
        let mut id = || {
            words
                .next()
                .filter(|id| is_session_id(id))
                .ok_or_else(invalid)
        };
        let mut value = match self {
            Self::List => json!({"action":"list"}),
            Self::Create if !args.trim().is_empty() => {
                json!({"action":"create","title":args.trim()})
            }
            Self::Get => json!({"action":"get","session_id":id()?}),
            Self::History => json!({"action":"history","session_id":id()?}),
            Self::Stop => json!({"action":"stop","session_id":id()?}),
            Self::Upload if !args.trim().is_empty() && Path::new(args.trim()).is_relative() => {
                json!({"action":"upload","local_path":args.trim()})
            }
            Self::Send | Self::Answer => {
                let (id, text) = aide_message_parts(args).ok_or_else(invalid)?;
                let action = if self == Self::Send { "send" } else { "answer" };
                json!({"action":action,"session_id":id,"text":text})
            }
            Self::SendJson => {
                let mut value: serde_json::Map<String, Value> = serde_json::from_str(args)
                    .map_err(|error| format!("AIDE send-json 参数无效：{error}"))?;
                if value.insert("action".into(), json!("send")).is_some() {
                    return Err("send-json 不需要 action 字段".into());
                }
                Value::Object(value)
            }
            _ => return Err(invalid()),
        };
        let numeric: &[&str] = match self {
            Self::List | Self::History => &["page", "size"],
            Self::Get => &["since"],
            Self::Stop => &[],
            _ => {
                return serde_json::from_value(value)
                    .map_err(|error| format!("AIDE 参数无效：{error}"))
            }
        };
        for field in numeric {
            if let Some(word) = words.next() {
                let number = word.parse::<u64>().map_err(|_| invalid())?;
                if *field != "since" && (number == 0 || (*field == "size" && number > 50)) {
                    return Err("AIDE 页码从 1 开始，每页 1–50 条".into());
                }
                value[*field] = json!(number);
            }
        }
        if words.next().is_some() {
            return Err(invalid());
        }
        serde_json::from_value(value).map_err(|error| format!("AIDE 参数无效：{error}"))
    }

    async fn run(self, args: &str, data: &Path, workspace: &Path) -> Result<String, String> {
        if self == Self::Help && args.trim().is_empty() {
            return Ok(AIDE_HELP.into());
        }
        let action = self.arguments(args)?;
        let body = match (self, &action) {
            (Self::Send, AideAction::Send { text, .. }) => format!("\n{text}"),
            _ => String::new(),
        };
        let result = action.run_in_session(data, workspace).await?;
        let id = || field(&result, "session_id");
        match self {
            Self::List => render_aide(&result),
            Self::Create => Ok(format!("AIDE 已创建会话 {}", id()?)),
            Self::Send | Self::SendJson => Ok(format!(
                "AIDE {} 已受理原文；未等待会话执行结果。{body}",
                id()?
            )),
            Self::Answer => Ok(format!("AIDE {} 已受理回答。", id()?)),
            Self::Stop => Ok(format!("AIDE {} 已受理停止请求。", id()?)),
            _ => serde_json::to_string_pretty(&result)
                .map_err(|error| format!("AIDE 回执无法显示：{error}")),
        }
    }
}

fn replace_file(root: &Path, data: &Path, args: &str) -> Result<String, String> {
    let fields: Vec<_> = args.split('`').collect();
    let ["", file, " ", old, " ", new, ""] = fields.as_slice() else {
        return Err("格式：!rumi replace `相对路径` `原文` `新文`".into());
    };
    if file.is_empty()
        || old.is_empty()
        || old == new
        || [file, old, new]
            .iter()
            .any(|text| text.contains(['\n', '\r', '\0']))
    {
        return Err("只支持一处单行文本替换，原文不能为空，新旧文本不能相同".into());
    }
    let relative = Path::new(file);
    if relative.components().any(
        |part| !matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.')),
    ) {
        return Err("只能编辑工作区内的普通相对路径".into());
    }
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    if !root.join(".git").exists() {
        return Err("Hub 未从 Git 工作区根目录启动".into());
    }
    let data = data.canonicalize().map_err(|error| error.to_string())?;
    let path = root.join(relative);
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("{file}：{error}"))?;
    if canonical != path || canonical.starts_with(data) {
        return Err("不能通过链接编辑文件，也不能修改 Rumi 数据目录".into());
    }
    let workspace: &dyn Workspace = &Local;
    let raw = workspace
        .read_text(&path)
        .map_err(|error| error.to_string())?;
    if raw.contains('\0') {
        return Err("只能编辑文本文件".into());
    }
    let Some(at) = raw.find(old) else {
        return Err("没有找到原文，文件未修改".into());
    };
    let next = at + old.chars().next().unwrap().len_utf8();
    if raw[next..].contains(old) {
        return Err("原文不唯一，文件未修改".into());
    }
    let expected = content_hash(raw.as_bytes());
    let mut replacement = raw;
    replacement.replace_range(at..at + old.len(), new);
    if workspace
        .write_if(&path, replacement.as_bytes(), Some(&expected))
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("文件已变化，未覆盖现有内容".into());
    }
    Ok(format!("已替换 `{file}` 中的一处文本。"))
}

pub(super) fn visible_executor_tasks(
    hub: &super::Inner,
    scope: Scope,
    asker: &str,
    channel: Option<&str>,
) -> Vec<ExecutorTask> {
    use rumi_core::protocol::{device_agent_parts, RUMI};

    let Some(access) = executor_read::Access::for_session(scope, asker) else {
        return Vec::new();
    };
    let qualified = channel.and_then(device_agent_parts);
    let mut jobs: Vec<_> = hub
        .jobs
        .values()
        .filter(|job| job.life == super::Life::Inflight)
        .collect();
    jobs.sort_unstable_by_key(|job| std::cmp::Reverse(job.seq));
    let mut seen = BTreeSet::new();
    jobs.into_iter()
        .filter_map(|job| {
            let record = super::types::card_record(&hub.data, job)?;
            if !access.can_read(&record) {
                return None;
            }
            let address = device_agent_parts(&job.runner);
            let runner_name = address
                .as_ref()
                .map_or(job.runner.as_str(), |(_, _, agent)| agent);
            let runner_name = if runner_name == "llm" {
                RUMI
            } else {
                runner_name
            };
            let executor =
                if !job.chat && !job.foreground && crate::ledger::task::runs_on_aide(&record) {
                    "aide"
                } else {
                    runner_name
                };
            let matches = match (channel, &qualified) {
                (None, _) => true,
                (Some(name), None) => executor == if name == "llm" { RUMI } else { name },
                (_, Some((owner, device, agent))) => {
                    let seat = hub.seats.get(super::job_host(job));
                    let dispatched_owner = address.as_ref().map(|(owner, _, _)| owner.as_str());
                    let dispatched_device = address.as_ref().map(|(_, device, _)| device.as_str());
                    let actual_owner = dispatched_owner
                        .filter(|owner| *owner != "*")
                        .or_else(|| seat.map(|seat| seat.person.as_str()));
                    let actual_device = dispatched_device.unwrap_or(&job.execution_device);
                    (*owner == "*" || actual_owner == Some(owner.as_str()))
                        && device == actual_device
                        && (agent == runner_name || (agent == "llm" && runner_name == RUMI))
                }
            };
            if !matches || !seen.insert(record.id.clone()) {
                return None;
            }
            Some(ExecutorTask {
                task_id: record.id,
                title: record.title,
                executor: executor.into(),
                runner: job.runner.clone(),
                copilot_session: job.copilot_session.clone(),
            })
        })
        .collect()
}

fn render_copilot(list: CopilotList) -> String {
    if list.total == 0 {
        return "当前会话没有可见的 Copilot 在途任务。".into();
    }
    let mut text = format!(
        "Copilot：当前会话可见的 Rumi 在途任务 {} 个（CLI 本机会话列表不提供运行状态）",
        list.total
    );
    if list.tasks.len() < list.total {
        text.push_str(&format!("，显示前 {} 个", list.tasks.len()));
    }
    for task in list.tasks {
        let session = if let Some(id) = task.local_session_id {
            format!("本机会话 {}", plain(&id, 96))
        } else {
            "本机最近 100 个会话中未核对到当前批次".into()
        };
        text.push_str(&format!(
            "\n- {} · {} · {session}",
            plain(&task.task_id, 48),
            plain(&task.title, 100)
        ));
    }
    text
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("读取结果缺少 {key}"))
}

fn plain(value: &str, limit: usize) -> String {
    crate::clip_head(&crate::agent::llm::one_line(value), limit)
}

fn render_task(record: &TaskRecord) -> String {
    let title = plain(&record.title, 100);
    let runner = plain(&record.runner, 48);
    let mut text = format!("任务 {} · {}", record.id, record.status.as_str());
    if !runner.is_empty() {
        text.push_str(&format!(" · {runner}"));
    }
    if !title.is_empty() {
        text.push_str(&format!("\n{title}"));
    }
    if !record.result.trim().is_empty() {
        text.push_str(&format!("\n账本记录：{}", plain(&record.result, 240)));
    }
    text
}

fn render_aide(value: &Value) -> Result<String, String> {
    let sessions = value["sessions"]
        .as_array()
        .ok_or("读取结果缺少 sessions")?;
    let total = value["total"].as_u64().ok_or("读取结果缺少 total")?;
    let count = sessions.len().min(50);
    let mut text = format!("AIDE 会话：共 {total} 个，显示 {count} 个");
    for session in sessions.iter().take(count) {
        let id = plain(field(session, "session_id")?, 96);
        let status = plain(session["status"].as_str().unwrap_or("状态未知"), 32);
        let title = plain(session["title"].as_str().unwrap_or("无标题"), 100);
        text.push_str(&format!("\n- {id} · {status} · {title}"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn aide_session_lane_exercises_every_operation_against_a_mock() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio_tungstenite::tungstenite::Message;

        let root =
            std::env::temp_dir().join(format!("rumi-aide-lane-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&root).unwrap();
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(root);
        let workspace = &fixture.0;
        let data = workspace.join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(workspace.join("probe.txt"), "synthetic attachment").unwrap();
        std::fs::write(
            data.join("key.json"),
            r#"{"token":"test","app_key":"test"}"#,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = json!({"aide":{
            "url":format!("http://{}", listener.local_addr().unwrap()),
            "workspace":"mock","tenant":"mock","portfolio":"mock",
            "portfolio_version":"version","key_file":"key.json"
        }});
        std::fs::write(data.join(crate::config::CONFIG_FILE), config.to_string()).unwrap();

        let server = tokio::spawn(async move {
            let steps = [
                "createSession",
                "listWorkspaceSessions",
                "listWorkspaceSessions",
                "getChatMessageHistory",
                "listWorkspaceSessions",
                "getChatMessageHistory",
                "upload",
                "chat:prompt",
                "listWorkspaceSessions",
                "getChatMessageHistory",
                "chat:answer",
                "chat:interrupt",
                "chat:interrupt",
            ];
            for (index, step) in steps.into_iter().enumerate() {
                let (stream, _) = listener.accept().await.unwrap();
                if step.starts_with("chat:") {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let frame = ws.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(request["payload"]["type"], step);
                    assert_eq!(request["payload"]["payload"]["session_id"], "SES_123456");
                    let items = &request["payload"]["payload"]["message_content"];
                    match step {
                        "chat:prompt" => assert_eq!(
                            items[0]["payload"]["path"],
                            "/mnt/nas/cloud_data/attachments/probe.txt"
                        ),
                        "chat:answer" => assert_eq!(
                            items[0],
                            json!({"type":"ai_question","question_id":"question-1","answer":"yes"})
                        ),
                        _ => {}
                    }
                    if index == 11 {
                        ws.send(Message::Text(
                            json!({"kind":"event","payload":{"type":"chat:state",
                            "payload":{"session_id":"SES_123456","state":"STREAMING"}}})
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        ws.close(None).await.unwrap();
                    } else {
                        ws.send(Message::Text(
                            json!({"kind":"response","id":request["id"],
                            "payload":{"success":true}})
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    continue;
                }
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(
                    line.starts_with(&format!(
                        "POST /v3/max/orca/public/{}/{step}{}",
                        if step == "upload" {
                            "filesystem"
                        } else {
                            "session"
                        },
                        if step == "upload" { "?" } else { " " }
                    )),
                    "{line}"
                );
                let mut length = 0;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(("content-length", value)) =
                        line.to_ascii_lowercase().split_once(':')
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let data = if step == "upload" {
                    assert!(String::from_utf8(body)
                        .unwrap()
                        .contains("synthetic attachment"));
                    json!({"fileId":"file-1","path":"cloud_data/attachments/probe.txt"})
                } else {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    match step {
                        "createSession" => {
                            assert_eq!(request["request"]["title"], "Synthetic probe");
                            json!({"sessionId":"SES_123456"})
                        }
                        "listWorkspaceSessions" => {
                            if index == 1 {
                                assert_eq!(request["request"]["page"], 2);
                                assert_eq!(request["request"]["size"], 1);
                            } else {
                                assert_eq!(request["request"]["sessionIds"], json!(["SES_123456"]));
                            }
                            json!({"total":1,"sessions":[{"sessionId":"SES_123456","status":"AWAITING_INPUT","title":"Synthetic probe"}]})
                        }
                        "getChatMessageHistory" => {
                            assert_eq!(request["request"]["sessionId"], "SES_123456");
                            if index == 5 {
                                assert_eq!(request["request"]["page"], 2);
                                assert_eq!(request["request"]["size"], 10);
                            }
                            json!({"total":1,"messages":[{"type":"ai_question","timestamp":2,"questions":[
                                {"id":"question-1","question":"Continue?","options":[{"label":"Continue","value":"yes"}]}
                            ]}]})
                        }
                        _ => unreachable!(),
                    }
                };
                let response = json!({"success":true,"data":data}).to_string();
                stream.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                ).as_bytes()).await.unwrap();
            }
        });

        let owner = Grants {
            workspace_owner: true,
            ..Grants::default()
        };
        let run = async |text, grants| {
            direct(text)
                .unwrap()
                .run(&data, Scope::Dm, "owner", None, grants, workspace)
                .await
        };
        assert!(run("!rumi aide stop SES_123456", Grants::default())
            .await
            .unwrap_err()
            .contains("工作区主人"));
        assert!(run(
            "!rumi aide send-json {\"magic_link\":\"ws://example.invalid\",\"text\":\"probe\"}",
            owner
        )
        .await
        .unwrap_err()
        .contains("SES_"));
        let card = TaskRecord {
            id: rumi_core::protocol::nid(),
            ..Default::default()
        };
        crate::ledger::task::save(&data, &card).unwrap();
        crate::ledger::task::bind_aide_execution(&data, &card.id, "SES_999999").unwrap();
        assert!(run("!rumi aide stop SES_999999", owner)
            .await
            .unwrap_err()
            .contains(&card.id));
        for (command, expected) in [
            ("/aide create Synthetic probe", "已创建会话 SES_123456"),
            (
                "/aide list 2 1",
                "SES_123456 · AWAITING_INPUT · Synthetic probe",
            ),
            ("!rumi aide get SES_123456", "effective_state"),
            ("!rumi aide history SES_123456 2 10", "\"page\": 2"),
            (
                "!rumi aide upload probe.txt",
                "/mnt/nas/cloud_data/attachments/probe.txt",
            ),
            (
                r#"!rumi aide send-json {"session_id":"SES_123456","attachments":[{"type":"file","path":"/mnt/nas/cloud_data/attachments/probe.txt"}]}"#,
                "已受理原文",
            ),
            ("!rumi aide answer SES_123456 Continue", "已受理回答"),
        ] {
            let receipt =
                tokio::time::timeout(std::time::Duration::from_secs(8), run(command, owner))
                    .await
                    .unwrap()
                    .unwrap_or_else(|error| panic!("{command}: {error}"));
            assert!(receipt.contains(expected), "{command}: {receipt}");
        }
        let stop = "!rumi aide stop SES_123456";
        assert!(run(stop, owner).await.unwrap_err().contains("未确认送达"));
        assert!(run(stop, owner).await.unwrap().contains("已受理停止请求"));
        server.await.unwrap();
    }

    #[test]
    fn quoted_commands_cannot_be_replayed_as_commands() {
        assert!(replayable_text("↩ owner：!rumi aide-reply SES_123456 原文").is_none());
        assert!(replayable_text("↩ owner：!rumi replace `file` `before` `after`").is_none());
        assert_eq!(replayable_text("↩ owner：发吧"), Some("发吧"));
    }

    #[test]
    fn aide_intent_uses_a_single_known_target_rather_than_a_command_prefix() {
        let current = "回复 AIDE SES_123456：原文";
        assert!(direct(current).is_none());
        assert_eq!(
            AideIntent::new(current, vec![]).unwrap().target,
            "SES_123456"
        );
        let previous = vec!["现在讨论 SES_100001"];
        assert_eq!(
            AideIntent::new("把原文发给这个会话", previous.clone())
                .unwrap()
                .target,
            "SES_100001"
        );
        assert!(AideIntent::new("↩ owner：发吧", previous).is_none());
        assert!(AideIntent::new("查 SES_100001 和 SES_100002", vec![]).is_none());
    }

    #[test]
    fn only_explicit_commands_bypass_the_model() {
        let id = "1a26d7e8840-1b";
        assert_eq!(direct(&format!("!rumi task {id}")), Some(Direct::Task(id)));
        assert_eq!(direct("!rumi aide-sessions"), Some(Direct::AideSessions));
        assert_eq!(direct("!rumi copilot-tasks"), Some(Direct::CopilotTasks));
        assert_eq!(direct("!rumi copilot-tasks 继续"), Some(Direct::Invalid));
        for text in [
            id,
            "aide会话",
            "看看aide会话",
            "查aide会话",
            "查一下aide会话",
            "查看aide会话",
            "列出aide会话",
            "aide会话列表",
            "Copilot 有哪些任务在处理？",
            "查卡 1a26d7e8840-1b",
            "1a26d7e8840-1b 看看这个",
            "1a26d7e8840-1b 到哪一步了？",
            "1a26d7e8840-1b 完成了吗？",
            "查执行器 health",
            "替换文件 `file` 中的 `old` 改成 `new`",
            "回复 AIDE SES_123456 原文",
            "发吧",
            "嗯，你回复一下吧",
        ] {
            assert_eq!(direct(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn direct_replacement_checks_identity_policy_and_exact_match_before_writing() {
        let root =
            std::env::temp_dir().join(format!("rumi-replace-{}", rumi_core::protocol::nid()));
        let data = root.join("rumi-data");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir(&data).unwrap();
        let file = root.join("file.txt");
        std::fs::write(&file, "中文标题\r\n重复重复\r\n").unwrap();
        let route = direct("!rumi replace `file.txt` `中文标题` `新标题`").unwrap();
        let edit = Grants {
            can_edit: true,
            ..Default::default()
        };
        for (scope, grants) in [(Scope::Room, edit), (Scope::Dm, Grants::default())] {
            assert!(route
                .run(&data, scope, "editor", None, grants, &root)
                .await
                .is_err());
        }
        let policy = data.join(crate::config::CONFIG_FILE);
        std::fs::write(&policy, r#"{"permissions":{"session":{"allow":["read"]}}}"#).unwrap();
        assert!(route
            .run(&data, Scope::Dm, "editor", None, edit, &root)
            .await
            .is_err());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "中文标题\r\n重复重复\r\n"
        );
        std::fs::write(&policy, r#"{"permissions":{"session":{"allow":["edit"]}}}"#).unwrap();
        for input in [
            "!rumi replace `file.txt` `重复` `单个`",
            "!rumi replace `file.txt` `不存在` `新标题`",
            "!rumi replace `../file.txt` `中文标题` `新标题`",
            "!rumi replace `.git/config` `中文标题` `新标题`",
            "!rumi replace `rumi-data/rumi.config.json` `edit` `shell`",
            "!rumi replace `file.txt` `中文标题` `新标题`\n再运行命令",
        ] {
            let route = direct(input).unwrap();
            assert!(
                route
                    .run(&data, Scope::Dm, "editor", None, edit, &root)
                    .await
                    .is_err(),
                "{input}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&policy).unwrap(),
            r#"{"permissions":{"session":{"allow":["edit"]}}}"#
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&file, root.join("link.txt")).unwrap();
            let link = direct("!rumi replace `link.txt` `中文标题` `新标题`").unwrap();
            assert!(link
                .run(&data, Scope::Dm, "editor", None, edit, &root)
                .await
                .is_err());
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "中文标题\r\n重复重复\r\n"
        );
        let receipt = route
            .run(&data, Scope::Dm, "editor", None, edit, &root)
            .await
            .unwrap();
        assert!(receipt.contains("file.txt"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "新标题\r\n重复重复\r\n"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
