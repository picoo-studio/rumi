//! Shared job execution. Transport and UI lifecycles live in their callers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, oneshot, watch};

use super::artifact_receipt::ArtifactReceipt;
use super::mention::prompt_text;
use super::run_log::*;
use crate::agent::llm::{self, Ev, Opts};
use rumi_core::protocol::{ClientMsg, Image, Phase, Scope, ServerMsg, RUMI, STOPPED};

#[derive(Clone)]
pub(super) struct JobReq {
    pub(super) job_id: String,
    pub(super) runner: String,
    pub(super) scope: Scope,
    pub(super) asker: String,
    pub(super) to: Option<String>,
    pub(super) text: String,
    pub(super) mcp_config: Option<String>,
    pub(super) images: Vec<Image>,
    pub(super) transcript: Vec<rumi_core::protocol::Line>,
    pub(super) edit: bool,
    pub(super) rumi: bool,
    pub(super) review: bool,
    pub(super) reissue: bool,
    pub(super) voice: String,
    pub(super) prior: String,
    /// Hub 按执行器选择的职责正文。
    pub(super) duty: String,
    /// 执行器 bot 的规则范围；空时用运行配置或当前执行器名。
    pub(super) rules_scope: String,
    pub(super) chat: bool,
    pub(super) task: bool,
    pub(super) foreground: bool,
    /// 定时运行：排队到线要跳过。
    pub(super) cron: bool,
    /// 进本地队列的时刻（毫秒），0 表示没进过队列。
    pub(super) queued_ms: u64,
    pub(super) context_state: Option<String>,
    continue_payload: Option<String>,
    pub(super) execution_device: String,
    pub(super) execution_role: String,
}

impl JobReq {
    pub(super) fn uses_local_copilot_task_worktree(&self) -> bool {
        self.task
            && !self.chat
            && !self.foreground
            && !self.cron
            && self.voice.trim().eq_ignore_ascii_case("copilot")
    }

    pub(super) fn from_server(msg: ServerMsg, name: &str) -> Option<Self> {
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            mcp_config,
            images,
            mut transcript,
            edit,
            rumi,
            review,
            voice,
            prior,
            duty,
            rules_scope,
            chat,
            task,
            foreground,
            cron,
        } = msg
        else {
            return None;
        };
        let context_state = transcript
            .iter()
            .find(|line| line.from == crate::ledger::context::STATE_FROM)
            .map(|line| line.text.clone());
        let continue_payload = transcript
            .iter()
            .find(|line| line.from == crate::task_ops::CONTINUE_FROM)
            .map(|line| line.text.clone());
        transcript.retain(|line| {
            line.from != crate::ledger::context::STATE_FROM
                && line.from != crate::task_ops::CONTINUE_FROM
        });
        Some(Self {
            job_id,
            runner: if rumi {
                RUMI.into()
            } else if voice.is_empty() {
                name.into()
            } else {
                voice.clone()
            },
            scope,
            asker,
            to,
            text,
            mcp_config,
            images,
            transcript,
            edit,
            rumi,
            review,
            reissue: false,
            voice,
            prior,
            duty,
            rules_scope,
            chat,
            task,
            foreground,
            cron,
            queued_ms: 0,
            context_state,
            continue_payload,
            execution_device: String::new(),
            execution_role: String::new(),
        })
    }

    pub(super) fn runs_on_aide(&self) -> bool {
        native_aide_state(self).is_some()
            || matches!(
                crate::task_ops::ContinueRequest::decode(self.continue_payload.as_deref().unwrap_or("")),
                Ok(Some(request)) if request.kind == "aide"
            )
    }
}

pub(crate) async fn run_from_server_job(
    msg: ServerMsg,
    runner: &str,
    execution_device: String,
    cancel: watch::Receiver<bool>,
    net: mpsc::Sender<ClientMsg>,
    edit: bool,
) {
    let Some(mut req) = JobReq::from_server(msg, runner) else {
        return;
    };
    req.execution_device = execution_device;
    req.execution_role = "hub".into();
    let rumi = req.rumi;
    // 执行器钉死了 CLI 的（copilot），这里就取那个绝对路径；其余执行器仍是 which_bin()。
    let bin = crate::agent::llm::which_bin_for(&req.voice);
    let cwd = crate::agent::llm::cwd();
    if rumi {
        run_rumi(
            req,
            net,
            bin,
            cwd,
            cancel,
            false,
            edit,
            true,
            Arc::new(Mutex::new(RunLog::default())),
            None,
        )
        .await;
    } else {
        run_plain(req, net, bin, cwd, true, cancel, None).await;
    }
}

pub(super) fn job_in_clear(job: &JobReq, scope: Scope, a: &str, b: &str, me: &str) -> bool {
    if job.scope != scope {
        return false;
    }
    match scope {
        Scope::Room => true,
        Scope::Dm => dm_other(me, a, b)
            .is_some_and(|other| job.to.as_deref() == Some(other.as_str()) || job.asker == other),
    }
}

pub(super) fn dm_other(me: &str, a: &str, b: &str) -> Option<String> {
    if me == a && !b.is_empty() {
        Some(b.to_string())
    } else if me == b && !a.is_empty() {
        Some(a.to_string())
    } else {
        None
    }
}
pub(super) async fn run_plain(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    allow_tools: bool,
    cancel: watch::Receiver<bool>,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) {
    if job.review {
        finish(&net, &job, Err(LEGACY_REVIEW_RETIRED.into())).await;
        return;
    }
    if run_manual_continue(&job, &net, &bin, &cwd, cancel.clone(), relay.clone()).await {
        return;
    }
    if run_native_aide_card(&job, &net, cancel.clone()).await {
        return;
    }
    if job.chat || job.foreground {
        let mut opts = packed(
            bin,
            cwd,
            job.text.clone(),
            if job.foreground { "foreground" } else { "chat" },
            turn_rec_with_relay(&job, relay.clone()),
        );
        attach_session(&mut opts, &job);
        opts.mcp_config = job.mcp_config.clone();
        let (res, gateway_diag) =
            drive(&net, &job, opts, cancel, true, false, &job.voice, None).await;
        finish_with_diag(&net, &job, res, gateway_diag).await;
        return;
    }
    let _ = net
        .send(prog(&job, Phase::Thinking, "正在接通中".into()))
        .await;
    let rec = turn_rec_with_relay(&job, relay.clone());
    let prompt = llm::prompt_for(
        job.scope,
        &job.asker,
        &prompt_text(&job.text),
        &job.transcript,
    );
    let prompt_log = None;
    let mut opts = packed(bin, cwd, with_log(prompt, &job), "plain", rec);
    attach_session(&mut opts, &job);
    opts.allow_tools = allow_tools;
    opts.mcp_config = job.mcp_config.clone();
    if let Some(logged) = prompt_log {
        opts.prompt_log = Some(with_log(logged, &job));
    }
    let (res, gateway_diag) = drive(&net, &job, opts, cancel, true, false, &job.voice, None).await;
    finish_with_diag(&net, &job, res, gateway_diag).await;
}

pub(super) async fn run_rumi(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    seat_can_edit: bool,
    seat_tools_enabled: bool,
    log: Arc<Mutex<RunLog>>,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) {
    if job.review {
        finish(&net, &job, Err(LEGACY_REVIEW_RETIRED.into())).await;
        return;
    }
    let cwd = if job.cron && job.edit && job.context_state.is_none() && seat_can_edit {
        match crate::repo_policy::prepare_task_worktree(&cwd, &job.job_id) {
            Ok(dir) => dir,
            Err(error) => {
                finish(&net, &job, Err(error)).await;
                return;
            }
        }
    } else {
        cwd
    };
    if run_manual_continue(&job, &net, &bin, &cwd, cancel.clone(), relay.clone()).await {
        return;
    }
    if run_native_aide_card(&job, &net, cancel.clone()).await {
        return;
    }
    let asked = if job.chat {
        job.text.clone()
    } else {
        prompt_text(&job.text)
    };
    let prior = job.prior.clone();
    let rec = turn_rec_with_relay(&job, relay);
    bot_turn(
        &job,
        &net,
        bin,
        cwd,
        cancel,
        side,
        seat_can_edit,
        seat_tools_enabled,
        &asked,
        &prior,
        false,
        &log,
        rec,
    )
    .await;
}

pub(super) fn pin_prior(prompt: String, prior: &str, stopped: bool, log: &str) -> String {
    let block = prior_progress(prior, stopped, log);
    if block.is_empty() {
        return prompt;
    }
    insert_before_ask(prompt, &block)
}

fn prior_progress(prior: &str, stopped: bool, log: &str) -> String {
    let _ = (prior, stopped, log);
    String::new()
}

async fn run_manual_continue(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    cancel: watch::Receiver<bool>,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> bool {
    let Some(payload) = job.continue_payload.as_deref() else {
        return false;
    };
    let request = match crate::task_ops::ContinueRequest::decode(payload) {
        Ok(None) => {
            finish(net, job, Err("缺少 Hub 续跑请求".into())).await;
            return true;
        }
        Ok(Some(request)) => request,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return true;
        }
    };
    if request.kind == "aide" {
        let result = execute_aide(
            job,
            net,
            &request.task_id,
            &request.session_id,
            &request.open,
            &request.prompt(),
            cancel,
        )
        .await;
        finish(net, job, result).await;
        return true;
    }
    let mut opts = packed(
        bin.into(),
        cwd.into(),
        request.prompt(),
        "continue",
        turn_rec_with_relay(job, relay),
    );
    attach_session(&mut opts, &job);
    opts.mcp_config = job.mcp_config.clone();
    opts.duty.clone_from(&job.duty);
    opts.rules_scope.clone_from(&job.rules_scope);
    opts.task_id = Some(request.task_id.clone());
    opts.source_job_id = (!job.job_id.is_empty()).then(|| job.job_id.clone());
    if let Err(error) = prepare_execution_context(&mut opts, job, crate::data_dir()).await {
        finish(net, job, Err(error)).await;
        return true;
    }
    let mut artifact = start_artifact_receipt(&opts, job).await;
    let (tx, mut rx) = mpsc::channel(32);
    let forward = async {
        while let Some(event) = rx.recv().await {
            match event {
                Ev::ToolEvent {
                    action,
                    target,
                    result,
                } => {
                    if let Some(artifact) = &mut artifact {
                        artifact.observe(&action, &target, &result);
                    }
                    let _ = net
                        .send(ClientMsg::TaskEvent {
                            job_id: job.job_id.clone(),
                            action,
                            target,
                            result,
                        })
                        .await;
                }
                Ev::Milestone(text) => {
                    let _ = net.send(prog(job, Phase::Note, text)).await;
                }
                Ev::Execution(state) => {
                    let _ = net
                        .send(prog(
                            job,
                            Phase::Pulse,
                            serde_json::to_string(&state).expect("execution serializes"),
                        ))
                        .await;
                }
                _ => {}
            }
        }
        artifact
    };
    let work = async {
        match request.kind.as_str() {
            "llm" => llm::resume(&job.voice, &request.session_id, opts, tx, cancel).await,
            // 没有可续接的执行器会话：在任务线上新开一轮，上下文来自任务线本身。
            crate::task_ops::THREAD_KIND => llm::run(opts, tx, cancel).await,
            _ => Err("未知执行器，未新建会话".into()),
        }
    };
    let (result, artifact) = tokio::join!(work, forward);
    send_artifact_receipt(net, job, artifact, &result).await;
    finish(net, job, result).await;
    true
}

fn native_aide_state(job: &JobReq) -> Option<serde_json::Value> {
    if job.chat || job.foreground {
        return None;
    }
    let state: serde_json::Value = serde_json::from_str(job.context_state.as_deref()?).ok()?;
    (state["dispatch"]["executor"] == "aide").then_some(state)
}

async fn run_native_aide_card(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    cancel: watch::Receiver<bool>,
) -> bool {
    let Some(state) = native_aide_state(job) else {
        return false;
    };
    let result = async {
        let task_id = state["id"].as_str().filter(|id| !id.is_empty())
            .ok_or("AIDE 卡缺少任务 ID，未发送")?;
        let session_id = state["aide_execution_session"]
            .as_str()
            .unwrap_or_default();
        let asked = prompt_text(&job.text);
        if asked.trim().is_empty() {
            return Err("AIDE 执行卡缺少指令，未发送".into());
        }
        let prompt = crate::prompts::task::native_aide_card_prompt(
            &asked,
            &state["dispatch"]["input"],
            &state["dispatch"]["output"]["reference"],
            &state["dispatch"]["output"]["subject"],
            &state["acceptance"],
        );
        execute_aide(job, net, task_id, session_id, "", &prompt, cancel).await
    }.await;
    finish(net, job, result).await;
    true
}

async fn execute_aide(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    task_id: &str,
    session_id: &str,
    open: &str,
    prompt: &str,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if !job.images.is_empty() {
        return Err("AIDE 执行卡不接收 Rumi 内联图片；请提供 AIDE 工作区资料坐标，未发送".into());
    }
    if prompt.trim().is_empty() {
        return Err("AIDE 执行卡缺少指令，未发送".into());
    }
    let rules = llm::execution_rules(&job.rules_scope, "aide");
    let prompt = crate::prompts::system::attach_rules(&rules, prompt);
    let prompt = crate::agent::tools::bot::attach_duty(&job.duty, &prompt);
    let client =
        crate::integrations::aide::Client::configured().map_err(|error| error.to_string())?;
    let work = async {
        if !session_id.is_empty() {
            match client.continue_session(session_id, open, &prompt).await {
                Ok(result) => return Ok(result),
                Err(crate::integrations::aide::Error::InvalidRequest(
                    crate::integrations::aide::NO_USABLE_LOCAL_SENDING_LINK,
                )) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        let created = client
            .create_session(&format!("task-{task_id}"))
            .await
            .map_err(|error| error.to_string())?;
        register_aide_session(net, &job.job_id, &created.session_id).await?;
        client
            .continue_session(&created.session_id, "", &prompt)
            .await
            .map_err(|error| error.to_string())
    };
    tokio::select! {
        biased;
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => Err(STOPPED.into()),
        result = work => result,
    }
}
pub(super) fn insert_before_ask(prompt: String, block: &str) -> String {
    for mark in ["当前消息（来自 ", "原话："] {
        if let Some(i) = prompt.rfind(mark) {
            let mut out = String::with_capacity(prompt.len() + block.len());
            out.push_str(&prompt[..i]);
            out.push_str(block);
            out.push_str(&prompt[i..]);
            return out;
        }
    }
    format!("{block}{prompt}")
}

type AideAck = oneshot::Sender<Result<(), String>>;
type AideAckKey = (String, String);
type AideAcks = Mutex<HashMap<AideAckKey, Option<AideAck>>>;

fn pending_aide_acks() -> &'static AideAcks {
    static ACKS: OnceLock<AideAcks> = OnceLock::new();
    ACKS.get_or_init(Mutex::default)
}

struct ForgetAideAck(AideAckKey);

impl Drop for ForgetAideAck {
    fn drop(&mut self) {
        pending_aide_acks().lock().unwrap().remove(&self.0);
    }
}

pub(crate) fn receive_aide_session_ack(msg: &ServerMsg) -> bool {
    let ServerMsg::AideSessionReceipt {
        job_id,
        session_id,
        error,
    } = msg
    else {
        return false;
    };
    if let Some(tx) = pending_aide_acks()
        .lock()
        .unwrap()
        .get_mut(&(job_id.clone(), session_id.clone()))
        .and_then(Option::take)
    {
        let _ = tx.send(error.clone().map_or(Ok(()), Err));
    }
    true
}

async fn register_aide_session(
    net: &mpsc::Sender<ClientMsg>,
    job_id: &str,
    session_id: &str,
) -> Result<(), String> {
    let (tx, rx) = oneshot::channel();
    let key = (job_id.to_string(), session_id.to_string());
    {
        use std::collections::hash_map::Entry;
        match pending_aide_acks().lock().unwrap().entry(key.clone()) {
            Entry::Vacant(entry) => entry.insert(Some(tx)),
            Entry::Occupied(_) => return Err("已有进行中的 AIDE 会话登记，未发送指令".into()),
        };
    }
    let _forget = ForgetAideAck(key);
    let wait = async {
        net.send(ClientMsg::TaskEvent {
            job_id: job_id.into(),
            action: crate::task_ops::AIDE_SESSION_ACTION.into(),
            target: session_id.into(),
            result: String::new(),
        })
        .await
        .map_err(|_| "登记通道断开".to_string())?;
        rx.await.map_err(|_| "Hub 登记回执通道断开".to_string())?
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .map_err(|_| "Hub 登记回执超时".to_string())
        .and_then(|result| result)
        .map_err(|error| format!("AIDE 会话 {session_id} 已创建但未确认登记，未发送指令：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job(text: &str, transcript: serde_json::Value) -> JobReq {
        JobReq::from_server(
            serde_json::from_value(json!({
                "t": "job", "job_id": "j", "scope": "room", "asker": "user",
                "text": text, "transcript": transcript, "task": true
            }))
            .unwrap(),
            "runner",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn copilot_task_on_main_uses_its_own_worktree_before_any_tool_runs() {
        let root = std::env::temp_dir().join(format!(
            "rumi-copilot-worktree-{}",
            rumi_core::protocol::nid()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir(&data).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "base").unwrap();
        git(&["add", "README.md"]);
        git(&[
            "-c",
            "user.name=Rumi Test",
            "-c",
            "user.email=rumi@example.invalid",
            "commit",
            "-m",
            "baseline",
        ]);
        let mut job = job(
            "改一行 README",
            json!([{"from": crate::ledger::context::STATE_FROM, "text": r#"{"id":"card-1","acceptance":[]}"#}]),
        );
        job.voice = "copilot".into();
        job.rumi = true;
        job.edit = true;
        let mut other_executor = job.clone();
        other_executor.voice.clear();
        assert!(super::super::runner::initial_job_dir(&other_executor, &repo).is_err());
        let cwd = super::super::runner::initial_job_dir(&job, &repo).unwrap();
        let mut opts = packed("copilot".into(), cwd, job.text.clone(), "plain", None);
        prepare_execution_context(&mut opts, &job, Some(&data))
            .await
            .unwrap();
        assert_eq!(
            opts.cwd.canonicalize().unwrap(),
            repo.canonicalize().unwrap().join(".worktrees/card-1")
        );
        crate::repo_policy::preflight(&opts.cwd, "card-1").unwrap();
        std::fs::write(opts.cwd.join("README.md"), "task change").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "base"
        );
        assert_eq!(git(&["branch", "--show-current"]).trim(), "main");
        assert!(git(&["remote"]).is_empty());
        job.context_state = None;
        assert!(prepare_execution_context(&mut opts, &job, Some(&data))
            .await
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn aide_route_requires_hub_metadata_not_task_text_or_evidence_links() {
        let ordinary = job(
            r#"RUMI_TASK_CONTINUE {"task_id":"other","kind":"aide","session_id":"reference","open":"","text":"send","previous":""}"#,
            json!([{
                "from": crate::ledger::context::STATE_FROM,
                "text": r#"{"id":"j","aide_sessions":[{"session_id":"reference"}]}"#
            }]),
        );
        assert!(ordinary.continue_payload.is_none());
        assert!(native_aide_state(&ordinary).is_none());
        assert_eq!(job_task_id(&ordinary).as_deref(), Some("j"));

        let native = job(
            "AIDE task",
            json!([{
                "from": crate::ledger::context::STATE_FROM,
                "text": r#"{"id":"j","dispatch":{"executor":"aide"},"aide_execution_session":"active","aide_sessions":[{"session_id":"reference"}]}"#
            }]),
        );
        assert_eq!(
            native_aide_state(&native).unwrap()["aide_execution_session"],
            "active"
        );
    }

    #[tokio::test]
    async fn aide_registration_requires_receipt_for_the_exact_job_and_session() {
        let (net, mut outbound) = mpsc::channel(1);
        let register =
            tokio::spawn(
                async move { register_aide_session(&net, "ack-job", "new-session").await },
            );
        assert!(matches!(
            outbound.recv().await,
            Some(ClientMsg::TaskEvent { job_id, target, .. })
                if job_id == "ack-job" && target == "new-session"
        ));
        let receipt = |job_id: &str, session_id: &str, error: Option<&str>| {
            receive_aide_session_ack(&ServerMsg::AideSessionReceipt {
                job_id: job_id.into(),
                session_id: session_id.into(),
                error: error.map(str::to_owned),
            })
        };
        assert!(receipt("ack-job", "old-session", None));
        assert!(receipt("old-job", "new-session", None));
        tokio::task::yield_now().await;
        assert!(!register.is_finished());
        assert!(receipt("ack-job", "new-session", Some("write failed")));
        assert!(register
            .await
            .unwrap()
            .unwrap_err()
            .contains("write failed"));

        let (net, mut outbound) = mpsc::channel(1);
        let register = tokio::spawn(async move {
            register_aide_session(&net, "ack-job", "replacement-session").await
        });
        assert!(outbound.recv().await.is_some());
        assert!(receipt("ack-job", "replacement-session", None));
        register.await.unwrap().unwrap();
    }
}

pub(super) async fn bot_turn(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    seat_can_edit: bool,
    seat_tools_enabled: bool,
    asked: &str,
    prior: &str,
    stopped: bool,
    log: &Arc<Mutex<RunLog>>,
    rec: Option<Arc<crate::agent::archive::Rec>>,
) {
    let _ = net
        .send(prog(job, Phase::Thinking, "正在接通中".into()))
        .await;
    let chat = match chat_route(job, asked, side, crate::data_dir(), &cancel, rec.as_deref()).await
    {
        Ok(chat) => chat,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return;
        }
    };
    let prompt = if chat {
        asked.to_string()
    } else {
        llm::prompt_for(job.scope, &job.asker, asked, &job.transcript)
    };
    let allow_tools = match resolve_rumi_tool_access(job, chat, seat_can_edit, seat_tools_enabled) {
        Ok(value) => value,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return;
        }
    };
    if allow_tools && job.rumi && crate::repo_policy::is_repository_card(asked) {
        let Some(task_id) = crate::repo_policy::task_id_from_state(job.context_state.as_deref())
        else {
            finish(net, job, Err("缺少任务 id，无法校验独立 worktree".into())).await;
            return;
        };
        if let Err(error) = crate::repo_policy::preflight(&cwd, &task_id) {
            finish(net, job, Err(error)).await;
            return;
        }
    }
    let mut opts = packed(
        bin,
        cwd,
        if chat {
            prompt
        } else {
            with_log(pin_prior(prompt, prior, stopped, &run_seen(side, log)), job)
        },
        if job.foreground {
            "foreground"
        } else if chat {
            "chat"
        } else {
            "bot"
        },
        rec,
    );
    attach_session(&mut opts, &job);
    opts.allow_tools = allow_tools;
    opts.mcp_config = job.mcp_config.clone();
    let (res, gateway_diag) =
        drive(net, job, opts, cancel, true, side, "", write_log(side, log)).await;
    finish_with_diag(net, job, res, gateway_diag).await;
}

const LEGACY_REVIEW_RETIRED: &str = "旧自动复审已退役；请在原任务卡显式补验";

fn resolve_rumi_tool_access(
    job: &JobReq,
    chat: bool,
    seat_can_edit: bool,
    seat_tools_enabled: bool,
) -> Result<bool, String> {
    if job.foreground {
        return Ok(seat_tools_enabled);
    }
    if chat {
        return Ok(seat_tools_enabled);
    }
    if !(job.edit || job.task) {
        return Ok(false);
    }
    if job.edit && !seat_can_edit {
        return Err("任务已授权代码执行，但目标执行席位未授权编辑能力".into());
    }
    if !seat_tools_enabled {
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn light_chat(job: &JobReq, asked: &str) -> bool {
    let _ = (job, asked);
    false
}

pub(super) async fn chat_route(
    job: &JobReq,
    asked: &str,
    side: bool,
    data: Option<&std::path::Path>,
    cancel: &watch::Receiver<bool>,
    rec: Option<&crate::agent::archive::Rec>,
) -> Result<bool, String> {
    let _ = (asked, side, data, cancel, rec);
    if job.chat {
        return Ok(true);
    }
    if job.task || job.context_state.is_some() {
        return Ok(false);
    }
    if light_chat(job, asked) {
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn turn_rec_with_relay(
    job: &JobReq,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> Option<Arc<crate::agent::archive::Rec>> {
    crate::data_dir().and_then(|dir| {
        crate::agent::archive::open_turn_with_relay(dir, &job.job_id, &job.asker, &job.text, relay)
    })
}

pub(super) fn with_log(prompt: String, job: &JobReq) -> String {
    if !crate::agent::archive::wants(&prompt_text(&job.text)) {
        return prompt;
    }
    let note =
        crate::agent::archive::prompt_note(crate::data_dir(), &prompt_text(&job.text), &job.job_id);
    if note.is_empty() {
        prompt
    } else {
        insert_before_ask(prompt, &note)
    }
}

fn attach_session(opts: &mut Opts, job: &JobReq) {
    opts.history_key = match job_task_id(job) {
        // 任务（含追问续跑、评审）走自己的任务线，不读房间聊天。
        Some(task_id) => crate::agent::task_thread::key(&task_id),
        // 交互 lane：用户消息触发的对话，共用房间/私信那条线。
        None if job.chat || job.foreground => crate::agent::rig_memory::history_key(
            job.scope,
            &job.asker,
            job.to.as_deref(),
            &job.runner,
        ),
        // 后台 lane（定时、任务执行、agent 派发）：一个 job 一条独立会话，
        // 不读 hist.json 里的房间历史，也不和别人抢同一条串行锁。
        None => crate::agent::task_thread::background_key(&job.job_id),
    };
    opts.history_peer = job.to.clone().unwrap_or_default();
    opts.asker = job.asker.clone();
    opts.runner = job.runner.clone();
}

/// 这个 job 属于哪个任务。聊天和前台对话不算任务。
fn job_task_id(job: &JobReq) -> Option<String> {
    if job.chat || job.foreground {
        return None;
    }
    if let Ok(Some(request)) =
        crate::task_ops::ContinueRequest::decode(job.continue_payload.as_deref().unwrap_or(""))
    {
        return Some(request.task_id);
    }
    crate::repo_policy::task_id_from_state(job.context_state.as_deref()).or_else(|| {
        crate::data_dir().and_then(|data| crate::ledger::task::owner(data, &job.job_id))
    })
}

pub(super) fn packed(
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    prompt: String,
    kind: &'static str,
    rec: Option<Arc<crate::agent::archive::Rec>>,
) -> Opts {
    Opts {
        bin,
        cwd,
        prompt,
        prompt_log: None,
        images: Vec::new(),
        kind,
        allow_tools: !matches!(kind, "steer"),
        mcp_config: None,
        rec,
        source_device: String::new(),
        source_role: String::new(),
        source_job_id: None,
        history_key: String::new(),
        history_peer: String::new(),
        asker: String::new(),
        runner: String::new(),
        gateway_diag: None,
        task_id: None,
        executor_task_lookup: None,
        duty: String::new(),
        rules_scope: String::new(),
    }
}

pub(super) async fn drive(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    mut opts: Opts,
    cancel: watch::Receiver<bool>,
    stream: bool,
    side: bool,
    voice: &str,
    log: Option<Arc<Mutex<RunLog>>>,
) -> (
    Result<String, String>,
    Option<rumi_core::protocol::GatewayDiag>,
) {
    opts.images = job.images.clone();
    opts.duty = job.duty.clone();
    opts.rules_scope = job.rules_scope.clone();
    opts.source_device = job.execution_device.clone();
    opts.source_role = job.execution_role.clone();
    opts.source_job_id = if job.job_id.is_empty() {
        None
    } else {
        Some(job.job_id.clone())
    };
    let gateway_diag = Arc::new(Mutex::new(None));
    opts.gateway_diag = Some(gateway_diag.clone());
    if let Err(error) = prepare_execution_context(&mut opts, job, crate::data_dir()).await {
        return (Err(error), None);
    }
    let mut artifact = start_artifact_receipt(&opts, job).await;
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let net2 = net.clone();
    let meta = job.clone();
    let forward = async move {
        let mut draft = String::new();
        while let Some(ev) = ev_rx.recv().await {
            if let Ev::Execution(state) = &ev {
                let text = serde_json::to_string(state).expect("execution state serializes");
                let _ = net2.send(prog(&meta, Phase::Pulse, text)).await;
                continue;
            }
            if let Ev::Plan(update) = &ev {
                let _ = net2
                    .send(ClientMsg::Plan {
                        job_id: meta.job_id.clone(),
                        items: update.items.clone(),
                        meta: update.meta.clone(),
                        meta_only: update.meta_only,
                    })
                    .await;
                continue;
            }
            if let Ev::TurnStats(stats) = &ev {
                let _ = net2
                    .send(ClientMsg::TurnStats {
                        job_id: meta.job_id.clone(),
                        stats: *stats,
                    })
                    .await;
                continue;
            }
            if let Ev::ToolEvent {
                action,
                target,
                result,
            } = &ev
            {
                if let Some(artifact) = &mut artifact {
                    artifact.observe(action, target, result);
                }
                let _ = net2
                    .send(ClientMsg::TaskEvent {
                        job_id: meta.job_id.clone(),
                        action: action.clone(),
                        target: target.clone(),
                        result: result.clone(),
                    })
                    .await;
                continue;
            }
            if let Some(log) = &log {
                let mut guard = log.lock().unwrap();
                match &ev {
                    Ev::Trace(s) => guard.push(s),
                    Ev::Delta(s) => {
                        draft.push_str(s);
                        guard.set_draft(&draft);
                    }
                    Ev::Replace(s) => {
                        draft = s.clone();
                        guard.set_draft(&draft);
                    }
                    _ => {}
                }
            }
            // Trace 只留在运行日志里，不进房间。
            if matches!(ev, Ev::Trace(_)) {
                continue;
            }
            if !stream {
                continue;
            }
            let (phase, text) = match ev {
                Ev::Status(text) => (Phase::Thinking, text),
                Ev::Milestone(text) => (Phase::Note, text),
                _ => continue,
            };
            let _ = net2.send(prog(&meta, phase, text)).await;
        }
        artifact
    };
    let voice = voice.to_string();
    let work = async move {
        if !voice.is_empty() {
            llm::run_voice(&voice, opts, ev_tx, cancel).await
        } else if side {
            llm::run_side(opts, ev_tx, cancel).await
        } else {
            llm::run(opts, ev_tx, cancel).await
        }
    };
    let (res, artifact) = tokio::join!(work, forward);
    send_artifact_receipt(net, job, artifact, &res).await;
    let gateway_diag = gateway_diag.lock().ok().and_then(|mut slot| slot.take());
    (res, gateway_diag)
}

async fn start_artifact_receipt(opts: &Opts, job: &JobReq) -> Option<ArtifactReceipt> {
    if !opts.allow_tools || job.chat || job.foreground || job.cron || job.job_id.is_empty() {
        return None;
    }
    ArtifactReceipt::start(&opts.cwd, job.context_state.as_deref()?).await
}

async fn send_artifact_receipt(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    artifact: Option<ArtifactReceipt>,
    result: &Result<String, String>,
) {
    let Some(artifact) = artifact.filter(|_| result.is_ok()) else {
        return;
    };
    let Some(event) = artifact.finish(&job.job_id).await else {
        return;
    };
    if let Err(error) = net.send(event).await {
        crate::log_err_here(&format!("产物写入回执发送失败：{error}"));
    }
}

async fn prepare_execution_context(
    opts: &mut Opts,
    job: &JobReq,
    data: Option<&std::path::Path>,
) -> Result<(), String> {
    llm::apply_pinned_bin(opts, &job.voice);
    prepare_task_context(opts, job);
    if !opts.allow_tools || !job.uses_local_copilot_task_worktree() {
        return Ok(());
    }
    let task_id = crate::repo_policy::task_id_from_state(job.context_state.as_deref())
        .ok_or("Copilot 任务缺少卡号，未启动执行器")?;
    let cwd = opts.cwd.clone();
    let data = crate::cli::data_dir(data.and_then(std::path::Path::to_str));
    opts.cwd = tokio::task::spawn_blocking(move || {
        crate::repo_policy::prepare_local_task_worktree(&cwd, &task_id, &data)
    })
    .await
    .map_err(|error| format!("Copilot worktree 准备线程退出：{error}"))?
    .map_err(|error| format!("Copilot worktree 准备失败，未启动执行器：{error}"))?;
    Ok(())
}

fn prepare_task_context(opts: &mut Opts, job: &JobReq) {
    let Some(state) = job.context_state.as_deref() else {
        return;
    };
    if opts.task_id.is_none() {
        opts.task_id = crate::repo_policy::task_id_from_state(Some(state));
    }
    let base = std::mem::take(&mut opts.prompt);
    opts.prompt = crate::prompts::task::assemble_with_task_state(&base, state);
    if let Some(logged) = opts.prompt_log.take() {
        opts.prompt_log = Some(crate::prompts::task::assemble_with_task_state(&logged, state));
    }
}

/// 第一段的运行日志。用户看不到。第二段问询从这里汇总，不从对话列表打住。
pub(super) async fn finish(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    res: Result<String, String>,
) {
    finish_with_diag(net, job, res, None).await;
}

pub(super) async fn finish_with_diag(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    res: Result<String, String>,
    gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
) {
    let (phase, text) = match res {
        Ok(text) => (Phase::Done, text),
        Err(e) => (Phase::Error, e),
    };
    let _ = net
        .send(prog_with_diag(job, phase, text, gateway_diag))
        .await;
}

pub(super) fn prog(job: &JobReq, phase: Phase, text: String) -> ClientMsg {
    prog_with_diag(job, phase, text, None)
}

pub(super) fn prog_with_diag(
    job: &JobReq,
    phase: Phase,
    text: String,
    gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
) -> ClientMsg {
    ClientMsg::Prog {
        job_id: job.job_id.clone(),
        scope: job.scope,
        asker: job.asker.clone(),
        to: job.to.clone(),
        phase,
        text,
        gateway_diag,
    }
}
