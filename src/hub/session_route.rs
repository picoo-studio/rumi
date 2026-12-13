use std::{
    collections::BTreeSet,
    path::{Component, Path},
    time::Duration,
};

use rig_core::tool::content_hash;
use rig_tools::workspace::{Local, Workspace};
use rumi_core::protocol::Scope;
use serde_json::{json, Value};

use crate::agent::tools::executor_read::{self, CopilotList, ExecutorTask, TaskLookup};
use crate::ledger::task::{self, TaskRecord};

const COMMAND_PREFIX: &str = "!rumi ";
const AIDE_REPLY_USAGE: &str = "格式：!rumi aide-reply SES_<会话号> <原文>";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Direct<'a> {
    Task(&'a str),
    AideSessions,
    CopilotTasks,
    Replace(&'a str),
    AideReply(&'a str),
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
        "aide-reply" => Direct::AideReply(args),
        _ => Direct::Invalid,
    })
}

pub(super) fn replayable_text(text: &str) -> Option<&str> {
    rumi_core::protocol::replayed_text(text).filter(|body| direct(body).is_none())
}

impl Direct<'_> {
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Task(_) => "show",
            Self::AideSessions => "list",
            Self::CopilotTasks => "copilot_sessions",
            Self::Replace(_) => "edit",
            Self::AideReply(_) => "aide_reply",
            Self::Script(_) => "script",
            Self::Invalid => "invalid_command",
        }
    }

    pub(super) fn is_write(&self) -> bool {
        matches!(self, Self::Replace(_) | Self::AideReply(_))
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
            Self::AideReply(args) => {
                if !grants.workspace_owner || scope != Scope::Dm {
                    return Err("AIDE 原会话回复只接受工作区主人的私信".into());
                }
                reply_to_aide(data, args).await
            }
            Self::Script(name) => {
                if scope != Scope::Dm || !grants.workspace_owner {
                    return Err("只读脚本仅可由工作空间主人在私信中查询".into());
                }
                executor_read::ensure_session_read_allowed(data)?;
                crate::integrations::read_script::run(data, name).await
            }
            Self::Invalid => Err(
                "未知命令或参数格式错误。!rumi 支持 task、aide-sessions、copilot-tasks、run-read、replace、aide-reply。".into(),
            ),
        }
    }
}

async fn reply_to_aide(data: &Path, args: &str) -> Result<String, String> {
    use crate::integrations::aide::{Client, Config};

    let (id, text) = args.split_once(' ').ok_or(AIDE_REPLY_USAGE)?;
    if !crate::integrations::aide::is_session_id(id) || text.trim().is_empty() {
        return Err(AIDE_REPLY_USAGE.into());
    }
    if let Some(task_id) = task::aide_bound_task(data, id)
        .map_err(|error| format!("无法确认 AIDE 会话的任务关联，未发送：{error}"))?
    {
        return Err(format!(
            "会话已挂到任务 {task_id}，请在 Ruminations 的原任务中回复，未发送"
        ));
    }
    let client = Client::new(
        Config::load_from_dir(data).map_err(|error| error.to_string())?,
        Duration::from_secs(30),
    )
    .map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(30), client.send_prompt(id, text, &[]))
        .await
        .map_err(|_| "等待送达回执超时；请先查原会话，勿直接重发".to_string())?
        .map_err(|error| format!("未确认送达：{error}；请先查原会话，勿直接重发"))?;
    Ok(format!("AIDE {id} 已受理原文；未等待该会话执行结果。"))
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
    let count = sessions.len().min(20);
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

    #[test]
    fn quoted_commands_cannot_be_replayed_as_commands() {
        assert!(replayable_text("↩ owner：!rumi aide-reply SES_123456 原文").is_none());
        assert!(replayable_text("↩ owner：!rumi replace `file` `before` `after`").is_none());
        assert_eq!(replayable_text("↩ owner：发吧"), Some("发吧"));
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
