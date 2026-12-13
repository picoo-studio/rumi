use std::{
    collections::BTreeSet,
    path::{Component, Path},
    sync::Arc,
    time::Duration,
};

use rig_core::tool::content_hash;
use rig_tools::workspace::{Local, Workspace};
use rumi_core::protocol::Scope;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::tools::executor_read;
use crate::agent::{archive::Rec, llm, local_model};
use crate::ledger::task::TaskRecord;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Direct<'a> {
    Task(&'a str),
    AideSessions,
    CopilotTasks,
    Replace(&'a str),
    Script(&'a str),
}

#[derive(Clone, Copy, Default)]
pub(super) struct Grants {
    pub(super) can_edit: bool,
    pub(super) workspace_owner: bool,
}

pub(super) fn direct(text: &str) -> Option<Direct<'_>> {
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
            Self::Script(_) => "script",
        }
    }

    pub(super) fn is_write(&self) -> bool {
        matches!(self, Self::Replace(_))
    }

    pub(super) async fn run(
        &self,
        data: &Path,
        scope: Scope,
        asker: &str,
        copilot_tasks: &[CopilotTask],
        grants: Grants,
        workspace: &Path,
    ) -> Result<String, String> {
        let access =
            || executor_read::Access::for_session(scope, asker).ok_or("会话身份不可用，未读取");
        match self {
            Self::Task(id) => {
                Ok(render_task(&executor_read::read_session_task(data, &access()?, id)?))
            }
            Self::AideSessions => {
                let args = json!({"action": "list"});
                render_aide(&executor_read::call_from(data, &access()?, &args).await?)
            }
            Self::CopilotTasks => {
                access()?;
                executor_read::ensure_session_read_allowed(data)?;
                read_copilot_tasks(copilot_tasks, crate::integrations::copilot::local_sessions())
                    .await
            }
            Self::Replace(args) => {
                use crate::security::perm::{self, Lane};
                if scope != Scope::Dm || !grants.can_edit {
                    return Err("直接替换只接受有编辑授权的私信".into());
                }
                let policy = perm::load(Some(data), Lane::Session);
                if let Some(reason) =
                    perm::reply_in(&policy, &json!({"toolName": "edit"}), Lane::Session).denial
                {
                    return Err(reason);
                }
                replace_file(workspace, data, args)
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

pub(super) struct CopilotTask {
    id: String,
    title: String,
    session: String,
}

pub(super) fn visible_copilot_tasks(
    hub: &super::Inner,
    scope: Scope,
    asker: &str,
) -> Vec<CopilotTask> {
    let Some(access) = executor_read::Access::for_session(scope, asker) else {
        return Vec::new();
    };
    let mut jobs: Vec<_> = hub
        .jobs
        .values()
        .filter(|job| job.runner == "copilot" && job.life == super::Life::Inflight)
        .collect();
    jobs.sort_unstable_by_key(|job| std::cmp::Reverse(job.seq));
    let mut seen = BTreeSet::new();
    jobs.into_iter()
        .filter_map(|job| {
            let record = super::types::card_record(&hub.data, job)?;
            if !access.can_read(&record) || !seen.insert(record.id.clone()) {
                return None;
            }
            Some(CopilotTask {
                id: record.id,
                title: record.title,
                session: job.copilot_session.clone(),
            })
        })
        .collect()
}

async fn read_copilot_tasks(
    tasks: &[CopilotTask],
    lookup: impl std::future::Future<Output = Result<BTreeSet<String>, String>>,
) -> Result<String, String> {
    if tasks.is_empty() {
        return Ok("当前会话没有可见的 Copilot 在途任务。".into());
    }
    Ok(render_copilot(tasks, &lookup.await?))
}

fn render_copilot(tasks: &[CopilotTask], sessions: &BTreeSet<String>) -> String {
    let mut text = format!(
        "Copilot：当前会话可见的 Rumi 在途任务 {} 个（CLI 本机会话列表不提供运行状态）",
        tasks.len()
    );
    for task in tasks {
        let session = if !task.session.is_empty() && sessions.contains(&task.session) {
            format!("本机会话 {}", plain(&task.session, 96))
        } else {
            "本机最近 100 个会话中未核对到当前批次".into()
        };
        text.push_str(&format!(
            "\n- {} · {} · {session}",
            plain(&task.id, 48),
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
        {"role":"system","content":"Classify the user request. Reply with exactly one JSON string: \"answer\", \"read\", \"task\", or \"clarify\". Read means an explicit read-only lookup. Task means an action that needs execution."},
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
                .run(&data, scope, "editor", &[], grants, &root)
                .await
                .is_err());
        }
        let policy = data.join(crate::config::CONFIG_FILE);
        std::fs::write(&policy, r#"{"permissions":{"session":{"allow":["read"]}}}"#).unwrap();
        assert!(route
            .run(&data, Scope::Dm, "editor", &[], edit, &root)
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
                    .run(&data, Scope::Dm, "editor", &[], edit, &root)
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
                .run(&data, Scope::Dm, "editor", &[], edit, &root)
                .await
                .is_err());
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "中文标题\r\n重复重复\r\n"
        );
        let receipt = route
            .run(&data, Scope::Dm, "editor", &[], edit, &root)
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
    async fn copilot_only_reports_cli_sessions_bound_to_visible_tasks() {
        let text = read_copilot_tasks(
            &[],
            async { panic!("no visible tasks should skip the CLI") },
        )
        .await
        .unwrap();
        assert!(text.contains("当前会话没有可见的 Copilot 在途任务"));

        let text = read_copilot_tasks(
            &[
                CopilotTask {
                    id: "visible-task".into(),
                    title: "Review".into(),
                    session: "observed-session".into(),
                },
                CopilotTask {
                    id: "another-task".into(),
                    title: "Build".into(),
                    session: "remote-session".into(),
                },
            ],
            async { Ok(BTreeSet::from(["observed-session".into(), "unrelated-session".into()])) },
        )
        .await
        .unwrap();
        assert!(text.contains("本机会话 observed-session"));
        assert!(text.contains("another-task · Build · 本机最近 100 个会话中未核对到"));
        assert!(!text.contains("unrelated-session"));
        assert!(!text.contains("remote-session"));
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
