use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

use rig_core::tool::content_hash;
use rig_tools::workspace::{Local, Workspace};
use rumi_core::protocol::Scope;
use serde_json::json;

use crate::agent::tools::task_read::{self, ExecutorTask, TaskLookup};
use crate::ledger::task::TaskRecord;

const COMMAND_PREFIX: &str = "!rumi ";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Direct<'a> {
    Task(&'a str),
    Replace(&'a str),
    Script(&'a str),
    Executor(&'a str),
    Invalid,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Grants {
    pub(super) can_edit: bool,
    pub(super) workspace_owner: bool,
}

pub(super) fn direct(text: &str) -> Option<Direct<'_>> {
    if let Some(input) = crate::agent::tools::executor::session_input(text) {
        return Some(Direct::Executor(input));
    }
    let text = text.trim_start();
    if text == "!rumi" {
        return Some(Direct::Invalid);
    }
    let command = text.strip_prefix(COMMAND_PREFIX)?;
    let (name, args) = command.split_once(' ').unwrap_or((command, ""));
    Some(match name {
        "task" if !args.is_empty() && !args.contains(char::is_whitespace) => Direct::Task(args),
        "run-read" => Direct::Script(args),
        "replace" => Direct::Replace(args),
        _ => Direct::Invalid,
    })
}

pub(super) fn replayable_text(text: &str) -> Option<&str> {
    rumi_core::protocol::replayed_text(text).filter(|body| direct(body).is_none())
}

pub(super) fn is_executor_command(text: &str) -> bool {
    matches!(direct(text), Some(Direct::Executor(_)))
}

impl Direct<'_> {
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Task(_) => "show",
            Self::Replace(_) => "edit",
            Self::Script(_) => "script",
            Self::Executor(_) => "executor",
            Self::Invalid => "invalid_command",
        }
    }

    pub(super) fn is_write(&self) -> bool {
        matches!(self, Self::Replace(_) | Self::Executor(_))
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
            task_read::Access::for_session(scope, asker)
                .map(|access| access.with_task_lookup(task_lookup))
                .ok_or("会话身份不可用，未读取")
        };
        match self {
            Self::Task(id) => Ok(render_task(&task_read::read_session_task(
                data,
                &access()?,
                id,
            )?)),
            Self::Replace(args) => {
                use crate::security::perm::{self, Lane};
                if scope != Scope::Dm || !grants.can_edit {
                    return Err("直接替换只接受有编辑授权的私信".into());
                }
                let policy = perm::load(Some(data), Lane::Session);
                if let Some(reason) = perm::reply(&policy, &json!({"toolName": "edit"})).denial {
                    return Err(reason);
                }
                replace_file(workspace, data, args)
            }
            Self::Script(name) => {
                if scope != Scope::Dm || !grants.workspace_owner {
                    return Err("只读脚本仅可由工作空间主人在私信中查询".into());
                }
                task_read::ensure_session_read_allowed(data)?;
                crate::integrations::read_script::run(data, name).await
            }
            Self::Executor(input) => {
                if scope != Scope::Dm || !grants.workspace_owner {
                    return Err("执行器管理命令仅接受工作空间主人的私信".into());
                }
                let args = crate::agent::tools::executor::session_args(input)?;
                let result =
                    crate::agent::tools::executor::owner_session(data, args, asker, true).await?;
                if result["status"] == "pending_confirmation" {
                    let [Some(recipient), Some(organization), Some(content), Some(confirm)] =
                        ["recipient", "organization", "text", "confirm"]
                            .map(|field| result[field].as_str())
                    else {
                        return Err("DWS 预览缺少收件人、正文或确认命令".into());
                    };
                    return Ok(crate::presentation::dws_preview(
                        recipient,
                        organization,
                        content,
                        confirm,
                    ));
                }
                Ok(result.to_string())
            }
            Self::Invalid => Err("未知命令或参数格式错误。\n\n\
                 **Rumi 会话命令**\n\n\
                 - `!rumi task <任务 ID>`：查看任务\n\
                 - `!rumi run-read <名称>`：运行只读脚本\n\
                 - `!rumi executor list`：在主人私信中管理执行器\n\
                 - ``!rumi replace `相对路径` `原文` `新文` ``：执行已授权的文本替换"
                .into()),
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

    let Some(access) = task_read::Access::for_session(scope, asker) else {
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
            let (task_id, title) = super::types::inspect_job_card(&hub.data, job, |record| {
                access
                    .can_read(record)
                    .then(|| (record.id.clone(), record.title.clone()))
            })
            .flatten()?;
            let address = device_agent_parts(&job.runner);
            let runner_name = address
                .as_ref()
                .map_or(job.runner.as_str(), |(_, _, agent)| agent);
            let runner_name = if runner_name == "llm" {
                RUMI
            } else {
                runner_name
            };
            let matches = match (channel, &qualified) {
                (None, _) => true,
                (Some(name), None) => runner_name == if name == "llm" { RUMI } else { name },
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
            if !matches || !seen.insert(task_id.clone()) {
                return None;
            }
            Some(ExecutorTask {
                task_id,
                title,
                executor: runner_name.into(),
                runner: job.runner.clone(),
            })
        })
        .collect()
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
        text.push_str("\n账本记录：\n");
        text.push_str(&record.result);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_commands_cannot_be_replayed_as_commands() {
        assert!(replayable_text("↩ owner：!rumi task card-123").is_none());
        assert!(replayable_text("↩ owner：!rumi replace `file` `before` `after`").is_none());
        assert_eq!(replayable_text("↩ owner：发吧"), Some("发吧"));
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
