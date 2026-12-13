use std::{
    collections::{BTreeSet, VecDeque},
    path::{Component, Path},
    sync::Arc,
    time::Duration,
};

use rig_core::tool::content_hash;
use rig_tools::workspace::{Local, Workspace};
use rumi_core::protocol::{Hist, Phase, Scope, RUMI};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::tools::executor_read::{self, CopilotList, ExecutorTask, TaskLookup};
use crate::agent::{archive::Rec, llm, local_model};
use crate::ledger::task::{self, TaskRecord};

const AIDE_REPLY_COMMAND: &str = "回复 AIDE ";
const AIDE_REPLY_USAGE: &str = "格式：回复 AIDE SES_<会话号> <原文>";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Direct<'a> {
    Task(&'a str),
    AideSessions,
    CopilotTasks,
    Replace(&'a str),
    AideReply { args: &'a str, confirmed: bool },
    Script(&'a str),
}

#[derive(Clone, Copy, Default)]
pub(super) struct Grants {
    pub(super) can_edit: bool,
    pub(super) workspace_owner: bool,
}

pub(super) fn direct(text: &str) -> Option<Direct<'_>> {
    if let Some(args) = text.trim_start().strip_prefix(AIDE_REPLY_COMMAND) {
        return Some(Direct::AideReply {
            args,
            confirmed: false,
        });
    }
    let text = text.trim();
    if let Some(args) = text.strip_prefix("替换文件 ") {
        return Some(Direct::Replace(args));
    }
    if text == "查执行器" {
        return Some(Direct::Script(""));
    }
    if let Some(name) = text
        .strip_prefix("查执行器")
        .filter(|name| name.starts_with(char::is_whitespace))
    {
        return Some(Direct::Script(name.trim()));
    }
    if text.lines().count() != 1 {
        return None;
    }
    let text = text.trim_end_matches(['。', '？', '?']).trim_end();
    let normalized = text.to_ascii_lowercase().replace(' ', "");
    if [
        "aide会话",
        "看看aide会话",
        "查aide会话",
        "查一下aide会话",
        "查看aide会话",
        "列出aide会话",
        "aide会话列表",
        "aide怎么样",
        "看看aide怎么样",
    ]
    .contains(&normalized.as_str())
    {
        return Some(Direct::AideSessions);
    }
    if [
        "copilot有哪些任务在处理",
        "copilot有哪些任务正在处理",
        "copilot正在处理哪些任务",
        "copilot在处理什么任务",
        "copilot在忙什么",
    ]
    .contains(&normalized.as_str())
    {
        return Some(Direct::CopilotTasks);
    }
    let id = progress_query_reference(text)
        .or_else(|| {
            ["查看任务卡", "查看任务", "查任务", "查卡", "任务 "]
                .iter()
                .find_map(|prefix| text.strip_prefix(prefix))
        })
        .or_else(|| text.strip_suffix(" 看看这个"))
        .unwrap_or(text)
        .trim()
        .trim_matches('`');
    let (time, serial) = id.split_once('-')?;
    let hex = |s: &str| s.bytes().all(|ch| ch.is_ascii_hexdigit());
    (time.len() == 11 && (1..=16).contains(&serial.len()) && hex(time) && hex(serial))
        .then_some(Direct::Task(id))
}

pub(super) fn is_aide_confirmation(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['。', '！', '!']).trim_end();
    let text = text
        .strip_prefix("嗯，")
        .or_else(|| text.strip_prefix("嗯,"))
        .unwrap_or(text)
        .trim_start();
    matches!(
        text,
        "发吧"
            | "你发吧"
            | "确认发送"
            | "发一下吧"
            | "帮我发一下"
            | "你回复一下吧"
            | "回复一下吧"
            | "帮我回复一下"
    )
}

pub(super) fn replayable_text(text: &str) -> Option<&str> {
    rumi_core::protocol::replayed_text(text).filter(|body| {
        !body.trim_start().starts_with(AIDE_REPLY_COMMAND) && !is_aide_confirmation(body)
    })
}

pub(super) fn previous_aide_draft<'a>(
    history: &'a VecDeque<Hist>,
    asker: &str,
    submission_id: &str,
    text: &str,
    now: u64,
) -> Option<(&'a str, &'a str)> {
    if submission_id.is_empty() {
        return None;
    }
    let mut recent = history.iter().rev().filter(|entry| {
        matches!(
            entry,
            Hist::Msg { .. }
                | Hist::Prog {
                    phase: Phase::Done | Phase::Error,
                    ..
                }
        )
    });
    let Hist::Msg {
        id,
        from,
        text: shown,
        ..
    } = recent.next()?
    else {
        return None;
    };
    if id != submission_id || from != asker || shown != text {
        return None;
    }
    let Hist::Prog {
        asker: recipient,
        runner,
        phase: Phase::Done,
        text: draft,
        ts,
        tag,
        task_id,
        ..
    } = recent.next()?
    else {
        return None;
    };
    const MAX_DRAFT_AGE_MS: u64 = 5 * 60_000;
    if recipient != asker
        || runner != RUMI
        || !tag.is_empty()
        || !task_id.is_empty()
        || *ts > now
        || now - ts > MAX_DRAFT_AGE_MS
    {
        return None;
    }
    aide_draft(draft)
}

pub(super) fn aide_draft(draft: &str) -> Option<(&str, &str)> {
    let (header, reply) = draft.strip_prefix("AIDE 回复草稿 ")?.split_once('\n')?;
    let session_id = header.strip_suffix('：')?;
    if !crate::integrations::aide::is_session_id(session_id)
        || reply.trim().is_empty()
        || reply.chars().count() > 2_000
    {
        return None;
    }
    Some((session_id, reply))
}

pub(super) fn progress_query_reference(text: &str) -> Option<&str> {
    let text = text
        .trim()
        .trim_end_matches(['?', '？', '。', '!', '！'])
        .trim();
    if text.chars().count() > 120 || text.contains(['\n', '\r', '，', ',', '；', ';']) {
        return None;
    }
    let reference = [
        "现在怎么样了",
        "怎么样了",
        "怎么样",
        "进度如何了",
        "进度如何",
        "进度怎样",
        "到哪一步了",
        "完成了吗",
        "做完了吗",
        "什么进度",
        "的进度",
    ]
    .into_iter()
    .find_map(|suffix| text.strip_suffix(suffix))?
    .trim()
    .trim_end_matches('的')
    .trim();
    let reference = reference.strip_prefix("任务 ").unwrap_or(reference).trim();
    let reference = reference
        .trim_matches(['`', '"', '「', '」', '“', '”'])
        .trim();
    (!reference.is_empty()).then_some(reference)
}

impl Direct<'_> {
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Task(_) => "show",
            Self::AideSessions => "list",
            Self::CopilotTasks => "copilot_sessions",
            Self::Replace(_) => "edit",
            Self::AideReply { .. } => "aide_reply",
            Self::Script(_) => "script",
        }
    }

    pub(super) fn is_write(&self) -> bool {
        matches!(self, Self::Replace(_) | Self::AideReply { .. })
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
            Self::AideReply { args, confirmed } => {
                if !grants.workspace_owner || (scope != Scope::Dm && !confirmed) {
                    return Err(
                        "AIDE 原会话回复只接受工作区主人的私信，或在房间确认刚展示的草稿".into(),
                    );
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
    let ["", file, " 中的 ", old, " 改成 ", new, ""] = fields.as_slice() else {
        return Err("格式：替换文件 `相对路径` 中的 `原文` 改成 `新文`".into());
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

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Answer,
    Read,
    Task,
    Clarify,
}

pub(super) fn shadow(data: &Path, text: &str, rec: Arc<Rec>) {
    if text.chars().take(241).count() > 240 {
        return;
    }
    let normalized = text.to_ascii_lowercase();
    if !["aide", "任务", "派单", "卡片", "查卡"]
        .iter()
        .any(|term| normalized.contains(term))
    {
        return;
    }
    let shadow = match llm::gateway_config_from(data) {
        Ok(Some(config)) => config.model_routing.classifier_shadow,
        Ok(_) => return,
        Err(error) => {
            crate::log_err(data, &error);
            return;
        }
    };
    let Some(shadow) = shadow else {
        return;
    };
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(slot) = SLOTS.try_acquire() else {
        return;
    };
    let config = local_model::ChatConfig {
        url: shadow.url,
        model: shadow.model,
        key_file: shadow.key_file,
        timeout_ms: 500,
        ..Default::default()
    };
    let text = text.to_owned();
    tokio::spawn(async move {
        let _slot = slot;
        rec.section("session-route-shadow", classify(&config, &text).await);
    });
}

async fn classify(config: &local_model::ChatConfig, text: &str) -> &'static str {
    let loopback = reqwest::Url::parse(&config.url).ok().is_some_and(|url| {
        url.host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback())
    });
    if !loopback {
        return "skipped: gateway is not a loopback IP";
    }
    let messages = json!([
        {"role":"system","content":crate::prompts::system::SESSION_ROUTE_SHADOW},
        {"role":"user","content":text}
    ]);
    match tokio::time::timeout(
        Duration::from_millis(500),
        local_model::chat_completion(config, messages),
    )
    .await
    {
        Ok(Ok(body)) => match serde_json::from_str::<Choice>(&body) {
            Ok(Choice::Answer) => "answer",
            Ok(Choice::Read) => "read",
            Ok(Choice::Task) => "task",
            Ok(Choice::Clarify) => "clarify",
            Err(_) => "invalid response",
        },
        Ok(Err(_)) => "gateway error",
        Err(_) => "timeout",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aide_reply_only_matches_the_immediately_previous_draft_for_the_same_user() {
        let draft = Hist::Prog {
            job_id: "draft".into(),
            scope: Scope::Room,
            asker: "owner".into(),
            runner: RUMI.into(),
            to: None,
            phase: Phase::Done,
            text: "AIDE 回复草稿 SES_123456：\n原文。\n第二行。".into(),
            ts: 1_000,
            gateway_diag: None,
            turn: None,
            tool_actions: Vec::new(),
            card_status: None,
            tag: String::new(),
            task_id: String::new(),
        };
        let message = |id: &str, from: &str, text: &str| Hist::Msg {
            id: id.into(),
            scope: Scope::Room,
            from: from.into(),
            to: None,
            text: text.into(),
            ts: 1_001,
            tag: String::new(),
            task_id: String::new(),
        };
        let confirmation = "嗯，你回复一下吧";
        let current = message("current", "owner", confirmation);
        let mut history = VecDeque::from([draft.clone(), current.clone()]);
        assert_eq!(
            previous_aide_draft(&history, "owner", "current", confirmation, 1_001),
            Some(("SES_123456", "原文。\n第二行。"))
        );
        assert!(previous_aide_draft(&history, "owner", "current", confirmation, 301_001).is_none());
        assert!(previous_aide_draft(&history, "owner", "previous", confirmation, 1_001).is_none());
        history.insert(1, message("interleaved", "other", "先别发"));
        assert!(previous_aide_draft(&history, "owner", "current", confirmation, 1_001).is_none());
        for text in ["嗯", "可以", "发吧？", "先别发吧", "发吧，然后部署"] {
            assert!(!is_aide_confirmation(text));
        }
        let history = VecDeque::from([draft, message("current", "other", confirmation)]);
        assert!(previous_aide_draft(&history, "other", "current", confirmation, 1_001).is_none());
        assert!(replayable_text("↩ owner：发吧").is_none());
    }

    #[test]
    fn only_exact_standalone_reads_bypass_the_model() {
        let id = "1a26d7e8840-1b";
        assert_eq!(direct(id), Some(Direct::Task(id)));
        assert_eq!(direct(&format!("查卡 `{id}`？")), Some(Direct::Task(id)));
        assert_eq!(direct(&format!("{id} 看看这个")), Some(Direct::Task(id)));
        assert_eq!(
            direct(&format!("任务 `{id}` 到哪一步了？")),
            Some(Direct::Task(id))
        );
        assert_eq!(direct(&format!("{id} 完成了吗？")), Some(Direct::Task(id)));
        assert_eq!(direct("看看 AIDE 会话。"), Some(Direct::AideSessions));
        assert_eq!(direct("AIDE 怎么样？"), Some(Direct::AideSessions));
        assert_eq!(
            direct("Copilot 有哪些任务在处理？"),
            Some(Direct::CopilotTasks)
        );
        for text in [
            "不要查 AIDE 会话",
            "看 AIDE 会话，然后清理",
            "看看 AIDE 会话\n清理任务",
            "AIDE 会话有问题，发给 copilot",
            "aide会话记录帮我看看",
            "aide怎么样，帮我重启",
            "Copilot 有哪些任务在处理，然后取消",
            "1a26d7e8840-1b 看看这个，然后继续",
            "1a26d7e8840-1b 看看这个\n顺便恢复",
            "1a26d7e8840-1b 1a26d7e8840-1c 看看这个",
            "1a26d7e8840-1b 到哪一步了，没完成就重跑",
            "1a26d7e8840-1b\n完成了吗",
            "1a26d7e8840-1b 和 1a26d7e8840-1c 完成了吗",
            "查卡 todo-123",
            "不用查卡 1a26d7e8840-1b",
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
        let route = direct("替换文件 `file.txt` 中的 `中文标题` 改成 `新标题`").unwrap();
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
            "替换文件 `file.txt` 中的 `重复` 改成 `单个`",
            "替换文件 `file.txt` 中的 `不存在` 改成 `新标题`",
            "替换文件 `../file.txt` 中的 `中文标题` 改成 `新标题`",
            "替换文件 `.git/config` 中的 `中文标题` 改成 `新标题`",
            "替换文件 `rumi-data/rumi.config.json` 中的 `edit` 改成 `shell`",
            "替换文件 `file.txt` 中的 `中文标题` 改成 `新标题`\n再运行命令",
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
            let link = direct("替换文件 `link.txt` 中的 `中文标题` 改成 `新标题`").unwrap();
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

    #[tokio::test]
    async fn classifier_reads_only_from_loopback_and_returns_a_fixed_choice() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                assert_eq!(body["model"], "local-router");
                assert_eq!(body["messages"][1]["content"], "查任务近况");
                axum::Json(json!({"choices": [{"message": {"content": "\"read\""}}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let key = std::env::temp_dir().join(format!("rumi-router-{}", rumi_core::protocol::nid()));
        std::fs::write(&key, "test").unwrap();
        let config = local_model::ChatConfig {
            url,
            model: "local-router".into(),
            key_file: key.display().to_string(),
            ..Default::default()
        };
        assert_eq!(classify(&config, "查任务近况").await, "read");
        let remote = local_model::ChatConfig {
            url: "https://example.invalid/v1/chat/completions".into(),
            ..config
        };
        assert_eq!(
            classify(&remote, "查任务近况").await,
            "skipped: gateway is not a loopback IP"
        );
        std::fs::remove_file(key).unwrap();
        server.abort();
    }
}
