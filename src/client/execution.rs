//! Shared job execution. Transport and UI lifecycles live in their callers.

use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

use super::artifact_receipt::ArtifactReceipt;
use super::mention::prompt_text;
use super::run_log::*;
use crate::agent::llm::{self, Ev, Opts};
use crate::task_ops::ContinueRequest;
use rumi_core::protocol::{ClientMsg, Image, Phase, Scope, ServerMsg, RUMI};
use serde_json::Value;

#[derive(Clone)]
pub(super) struct JobReq {
    pub(super) job_id: String,
    pub(super) runner: String,
    pub(super) scope: Scope,
    pub(super) asker: String,
    pub(super) to: Option<String>,
    pub(super) text: String,
    pub(super) images: Vec<Image>,
    pub(super) transcript: Vec<rumi_core::protocol::Line>,
    pub(super) edit: bool,
    pub(super) rumi: bool,
    pub(super) reissue: bool,
    pub(super) voice: String,
    pub(super) chat: bool,
    pub(super) task: bool,
    pub(super) foreground: bool,
    /// 定时运行：排队到线要跳过。
    pub(super) cron: bool,
    /// 进本地队列的时刻（毫秒），0 表示没进过队列。
    pub(super) queued_ms: u64,
    context_state: Option<Arc<Result<Value, serde_json::Error>>>,
    continue_request: Option<Result<ContinueRequest, String>>,
    pub(super) execution_device: String,
    pub(super) execution_role: String,
}

impl JobReq {
    pub(super) fn is_command_task(&self) -> bool {
        self.task && !self.chat && !self.foreground && !self.cron
    }

    pub(super) fn local_command(
        &self,
        data: &std::path::Path,
    ) -> Result<Option<crate::executor::ExecutorCommand>, String> {
        crate::executor::execution_command(data, &self.voice)
    }

    pub(super) fn from_server(msg: ServerMsg, name: &str) -> Option<Self> {
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            images,
            mut transcript,
            edit,
            rumi,
            voice,
            prior: _,
            chat,
            task,
            foreground,
            cron,
        } = msg
        else {
            return None;
        };
        let mut context_state = None;
        let mut continue_request = None;
        transcript.retain(|line| match line.from.as_str() {
            crate::ledger::context::STATE_FROM => {
                context_state.get_or_insert_with(|| Arc::new(serde_json::from_str(&line.text)));
                false
            }
            crate::task_ops::CONTINUE_FROM => {
                continue_request.get_or_insert_with(|| {
                    ContinueRequest::decode(&line.text)?
                        .ok_or_else(|| "缺少 Hub 续跑请求".to_string())
                });
                false
            }
            _ => true,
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
            images,
            transcript,
            edit,
            rumi,
            reissue: false,
            voice,
            chat,
            task,
            foreground,
            cron,
            queued_ms: 0,
            context_state,
            continue_request,
            execution_device: String::new(),
            execution_role: String::new(),
        })
    }

    pub(super) fn has_retired_adapter(&self) -> bool {
        !self.chat
            && !self.foreground
            && self
                .task_context()
                .is_some_and(|state| !state["dispatch"]["executor"].is_null())
    }

    fn task_context(&self) -> Option<&Value> {
        self.context_state.as_deref()?.as_ref().ok()
    }

    pub(super) fn context_task_id(&self) -> Option<&str> {
        let id = self.task_context()?["id"].as_str()?.trim();
        (!id.is_empty()).then_some(id)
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
    let bin = crate::agent::llm::which_bin();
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
    if run_manual_continue(&job, &net, &bin, &cwd, cancel.clone(), relay.clone()).await {
        return;
    }
    if job.has_retired_adapter() {
        finish(&net, &job, Err(crate::ledger::task::RETIRED_ADAPTER.into())).await;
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
    let mut opts = packed(bin, cwd, prompt, "plain", rec);
    attach_session(&mut opts, &job);
    opts.allow_tools = allow_tools;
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
    let cwd = if job.cron && job.edit && job.context_state.is_none() && seat_can_edit {
        match crate::repo_policy::prepare_task_worktree(&cwd, &job.job_id) {
            Ok(dir) => dir,
            Err(error) => {
                // 显式标记准备失败，hub 据上一轮是否仍在跑判 Skipped/Failed。
                let error = if job.cron {
                    format!(
                        "{}：{error}",
                        rumi_core::protocol::CRON_WORKTREE_PREP_FAILED
                    )
                } else {
                    error
                };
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
    if job.has_retired_adapter() {
        finish(&net, &job, Err(crate::ledger::task::RETIRED_ADAPTER.into())).await;
        return;
    }
    let asked = if job.chat {
        job.text.clone()
    } else {
        prompt_text(&job.text)
    };
    let rec = turn_rec_with_relay(&job, relay);
    run_rumi_turn(
        &job,
        &net,
        bin,
        cwd,
        cancel,
        side,
        seat_can_edit,
        seat_tools_enabled,
        &asked,
        &log,
        rec,
    )
    .await;
}

async fn run_manual_continue(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    cancel: watch::Receiver<bool>,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> bool {
    let Some(request) = &job.continue_request else {
        return false;
    };
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            finish(net, job, Err(error.clone())).await;
            return true;
        }
    };
    if job.has_retired_adapter()
        || !matches!(request.kind.as_str(), "llm" | crate::task_ops::THREAD_KIND)
    {
        finish(net, job, Err("旧版续跑适配器已退出，未新建会话".into())).await;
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
    async fn task_lane_device_name_identity_keeps_rumi_rule_scope() {
        let data = std::env::temp_dir().join(format!(
            "rumi-task-lane-scope-{}",
            rumi_core::protocol::nid()
        ));
        let notes = data.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(data.join("executors")).unwrap();
        let body = "总则正文：有直连就不建卡，先执行再声明。";
        std::fs::write(
            notes.join("Rule-Rumi-总则.md"),
            format!("---\nscope: rumi\n---\n{body}\n"),
        )
        .unwrap();
        // Hub 按席位派任务卡时 voice 为空、rumi=false，收端客户端登录名是设备/席位名 mac。
        let job = JobReq::from_server(
            serde_json::from_value(json!({
                "t": "job", "job_id": "j-task", "scope": "room", "asker": "mac",
                "text": "改一处代码", "transcript": [], "task": true,
                "voice": "", "rumi": false
            }))
            .unwrap(),
            "mac",
        )
        .unwrap();
        assert_eq!(job.runner, "mac");
        let mut opts = packed("worker".into(), ".".into(), job.text.clone(), "plain", None);
        prepare_execution_context(&mut opts, &job, Some(&data))
            .await
            .unwrap();
        assert_eq!(
            opts.runner, "rumi",
            "收端 job 的执行器身份应落到内置 rumi，而不是设备名"
        );
        let executor = crate::prompts::system::executor_scope(&opts.runner);
        let block = crate::prompts::system::rule_notes_block(
            &notes,
            &crate::agent::model_gateway::ChatConfig::default(),
            &opts.rules_scope,
            &executor,
        );
        assert!(block.contains(body), "任务 lane 开场缺总则正文：{block}");
        // 具名执行器（本机登记或显式 voice）的身份不被改写。
        std::fs::create_dir_all(data.join("executors/reviewer")).unwrap();
        std::fs::write(
            data.join("executors/reviewer/executor.json"),
            r#"{"id":"reviewer"}"#,
        )
        .unwrap();
        assert_eq!(
            crate::executor::job_identity(&data, false, "", "reviewer"),
            "reviewer"
        );
        assert_eq!(
            crate::executor::job_identity(&data, false, "copilot", "mac"),
            "copilot"
        );
        assert_eq!(
            crate::executor::job_identity(&data, false, "", "mac"),
            "rumi"
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn retired_adapter_guard_uses_only_hub_task_state() {
        let state = r#"{"dispatch":{"executor":"retired-v1"}}"#;
        assert!(!job(state, json!([{"from":"requester","text":state}])).has_retired_adapter());
        assert!(job(
            "执行任务",
            json!([{"from":crate::ledger::context::STATE_FROM,"text":state}]),
        )
        .has_retired_adapter());
    }

    #[test]
    fn malformed_first_task_context_cannot_be_replaced_by_a_later_marker() {
        let marker = crate::ledger::context::STATE_FROM;
        let job = job(
            "执行任务",
            json!([
                {"from": marker, "text": "not JSON"},
                {"from": marker, "text": r#"{"id":"other","dispatch":{"executor":"retired"}}"#},
                {"from": "requester", "text": "visible history"}
            ]),
        );
        assert_eq!(job.context_task_id(), None);
        assert!(!job.has_retired_adapter());
        assert_eq!(job.transcript.len(), 1);
        let mut opts = packed("worker".into(), ".".into(), job.text.clone(), "plain", None);
        opts.prompt_log = Some("audit".into());
        prepare_task_context(&mut opts, &job);
        assert_eq!(opts.prompt, job.text);
        assert_eq!(opts.prompt_log.as_deref(), Some("audit"));
    }

    #[tokio::test]
    async fn invalid_hub_continuation_stops_instead_of_starting_a_new_turn() {
        let marker = crate::task_ops::CONTINUE_FROM;
        let later = ContinueRequest {
            task_id: "card-1".into(),
            kind: "llm".into(),
            session_id: String::new(),
            open: String::new(),
            text: "后来一条续跑请求".into(),
            previous: String::new(),
        }
        .encode();
        for (payload, expected) in [
            ("not a continuation", "缺少 Hub 续跑请求"),
            (crate::task_ops::CONTINUE_PREFIX, "手动继续请求损坏"),
        ] {
            let job = job(
                "fixture",
                json!([{"from": marker, "text": payload}, {"from": marker, "text": later}]),
            );
            let (net, mut events) = mpsc::channel(2);
            let (_stop, cancel) = watch::channel(false);
            let unused = std::path::Path::new("unused");
            assert!(run_manual_continue(&job, &net, unused, unused, cancel, None).await);
            assert!(matches!(
                events.try_recv().unwrap(),
                ClientMsg::Prog { phase: Phase::Error, text, .. } if text.starts_with(expected)
            ));
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn configured_command_uses_its_own_worktree_before_any_tool_runs() {
        let root = std::env::temp_dir().join(format!(
            "rumi-command-worktree-{}",
            rumi_core::protocol::nid()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir(&data).unwrap();
        let registry = data.join("executors/sample-worker");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("executor.json"),
            r#"{"id":"sample-worker","local":true,"command":["test-worker","serve","--rpc-stdio"]}"#,
        )
        .unwrap();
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
            json!([{"from": crate::ledger::context::STATE_FROM, "text": r#"{"id":"card-1"}"#}]),
        );
        job.voice = "sample-worker".into();
        job.rumi = true;
        job.edit = true;
        let mut other_executor = job.clone();
        other_executor.voice.clear();
        assert!(super::super::runner::initial_job_dir(&other_executor, &repo, &data).is_err());
        let cwd = super::super::runner::initial_job_dir(&job, &repo, &data).unwrap();
        let mut opts = packed(
            "default-worker".into(),
            cwd,
            job.text.clone(),
            "plain",
            None,
        );
        opts.mcp_config = Some("requester MCP".into());
        prepare_execution_context(&mut opts, &job, Some(&data))
            .await
            .unwrap();
        assert_eq!(opts.bin, std::path::Path::new("test-worker"));
        assert_eq!(
            opts.command_args.as_deref(),
            Some(["serve".into(), "--rpc-stdio".into()].as_slice())
        );
        assert!(opts.command_only);
        assert!(opts.omit_rumi_mcp);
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
}

async fn run_rumi_turn(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    seat_can_edit: bool,
    seat_tools_enabled: bool,
    asked: &str,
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
    let mut opts = packed(
        bin,
        cwd,
        prompt,
        if job.foreground {
            "foreground"
        } else if chat {
            "chat"
        } else {
            "workspace"
        },
        rec,
    );
    attach_session(&mut opts, &job);
    opts.allow_tools = allow_tools;
    let (res, gateway_diag) =
        drive(net, job, opts, cancel, true, side, "", write_log(side, log)).await;
    finish_with_diag(net, job, res, gateway_diag).await;
}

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
    if let Some(Ok(request)) = &job.continue_request {
        return Some(request.task_id.clone());
    }
    job.context_task_id().map(str::to_owned).or_else(|| {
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
        command_only: false,
        command_args: None,
        omit_rumi_mcp: false,
        cwd,
        prompt,
        prompt_log: None,
        images: Vec::new(),
        kind,
        allow_tools: !matches!(kind, "steer"),
        mcp_config: None,
        session_mcp_data: None,
        rec,
        source_device: String::new(),
        source_role: String::new(),
        source_job_id: None,
        card_wake: false,
        history_key: String::new(),
        history_peer: String::new(),
        asker: String::new(),
        runner: String::new(),
        gateway_diag: None,
        task_id: None,
        executor_task_lookup: None,
        executor_action_prepare: None,
        duty: String::new(),
        rules_scope: String::new(),
        session_options: None,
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
    ArtifactReceipt::start(&opts.cwd, job.task_context()?).await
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
    let default_data;
    let data = match data {
        Some(data) => data,
        None => {
            default_data = crate::data_dir_or_default();
            &default_data
        }
    };
    if let Some(command) = job.local_command(data)? {
        opts.bin = command.bin;
        opts.command_only = true;
        opts.command_args = command.args;
        opts.omit_rumi_mcp = !command.inherit_mcp;
        opts.session_options = command.session_options;
    }
    // 执行器身份 = 显式 voice 或本机登记的执行器；空 voice 的收端 job 跑的是内置 rumi，
    // 收端登录名/设备名不能当执行器身份，否则规则范围判成设备名而漏掉 Rule- 总则。
    opts.runner = crate::executor::job_identity(data, job.rumi, &job.voice, &job.runner);
    match crate::executor::executor_prompt(data, job.rumi, &job.voice, &job.runner) {
        Ok((duty, scope)) => {
            opts.duty = duty;
            opts.rules_scope = scope;
        }
        Err(error) => crate::log_err_here(&error),
    }
    prepare_task_context(opts, job);
    if !opts.allow_tools || !opts.command_only || !job.is_command_task() {
        return Ok(());
    }
    let task_id = job
        .context_task_id()
        .ok_or("命令执行任务缺少卡号，未启动执行器")?
        .to_owned();
    let cwd = opts.cwd.clone();
    let data = data.to_owned();
    opts.cwd = tokio::task::spawn_blocking(move || {
        crate::repo_policy::prepare_local_task_worktree(&cwd, &task_id, &data)
    })
    .await
    .map_err(|error| format!("worktree 准备线程退出：{error}"))?
    .map_err(|error| format!("worktree 准备失败，未启动执行器：{error}"))?;
    Ok(())
}

fn prepare_task_context(opts: &mut Opts, job: &JobReq) {
    let Some(state) = job.context_state.as_deref() else {
        return;
    };
    let state = match state {
        Ok(state) => state,
        Err(error) => {
            eprintln!("任务上下文解析失败：{error}");
            return;
        }
    };
    if opts.task_id.is_none() {
        opts.task_id = job.context_task_id().map(str::to_owned);
    }
    let base = std::mem::take(&mut opts.prompt);
    let cwd = opts.cwd.clone();
    opts.prompt = crate::ledger::context::assemble(&base, state, &cwd);
    if let Some(logged) = opts.prompt_log.take() {
        opts.prompt_log = Some(crate::ledger::context::assemble(&logged, state, &cwd));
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
