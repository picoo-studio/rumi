//! Shared job execution. Transport and UI lifecycles live in their callers.

use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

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
    pub(super) duty: String,
    pub(super) chat: bool,
    pub(super) task: bool,
    pub(super) foreground: bool,
    /// 定时任务派发的卡：排队到线要跳过。
    pub(super) cron: bool,
    /// 进本地队列的时刻（毫秒），0 表示没进过队列。
    pub(super) queued_ms: u64,
    pub(super) context_state: Option<String>,
    pub(super) execution_device: String,
    pub(super) execution_role: String,
}

impl JobReq {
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
            .find(|line| line.from == crate::dispatch_log::context::STATE_FROM)
            .map(|line| line.text.clone());
        transcript.retain(|line| line.from != crate::dispatch_log::context::STATE_FROM);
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
            chat,
            task,
            foreground,
            cron,
            queued_ms: 0,
            context_state,
            execution_device: String::new(),
            execution_role: String::new(),
        })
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
    if job.chat {
        let mut opts = packed(
            bin,
            cwd,
            job.text.clone(),
            "chat",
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
    let prompt = match llm::prompt_for(
        "",
        job.scope,
        &job.asker,
        &prompt_text(&job.text),
        &job.transcript,
        allow_tools,
        false,
    ) {
        Ok(prompt) => prompt,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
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
    if run_manual_continue(&job, &net, &bin, &cwd, cancel.clone(), relay.clone()).await {
        return;
    }
    let agent = String::new();
    let asked = if job.chat {
        job.text.clone()
    } else {
        prompt_text(&job.text)
    };
    let prior = job.prior.clone();
    let rec = turn_rec_with_relay(&job, relay);
    bot_turn(
        &agent,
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
    let request = match crate::task_ops::ContinueRequest::decode(&job.text) {
        Ok(None) => return false,
        Ok(Some(request)) => request,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return true;
        }
    };
    let mut opts = packed(
        bin.into(),
        cwd.into(),
        request.prompt(),
        "continue",
        turn_rec_with_relay(job, relay),
    );
    attach_session(&mut opts, &job);
    opts.mcp_config = job.mcp_config.clone();
    opts.task_id = Some(request.task_id.clone());
    opts.source_job_id = (!job.job_id.is_empty()).then(|| job.job_id.clone());
    prepare_task_context(&mut opts, job);
    let (tx, mut rx) = mpsc::channel(32);
    let forward = async {
        while let Some(event) = rx.recv().await {
            match event {
                Ev::ToolEvent {
                    action,
                    target,
                    result,
                } => {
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
    };
    let work = async {
        match request.kind.as_str() {
            "llm" => llm::resume(&job.voice, &request.session_id, opts, tx, cancel).await,
            // 没有可续接的执行器会话：在任务线上新开一轮，上下文来自任务线本身。
            crate::task_ops::THREAD_KIND => llm::run(opts, tx, cancel).await,
            "aide" => {
                let client = match crate::aide::Client::configured() {
                    Ok(client) => client,
                    Err(error) => return Err(error.to_string()),
                };
                let mut cancel = cancel;
                let prompt = request.prompt();
                let continue_current = tokio::select! {
                    biased;
                    _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => return Err(STOPPED.into()),
                    result = client.continue_session(&request.session_id, &request.open, &prompt) => result,
                };
                match continue_current {
                    Ok(result) => Ok(result),
                    Err(crate::aide::Error::InvalidRequest(
                        crate::aide::NO_USABLE_LOCAL_SENDING_LINK,
                    )) => {
                        let created = client
                            .create_session(&format!("task-{}-continue", request.task_id))
                            .await
                            .map_err(|error| error.to_string())?;
                        rebind_task_aide_session(&request.task_id, &created.session_id)?;
                        tokio::select! {
                            biased;
                            _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => return Err(STOPPED.into()),
                            result = client.continue_session(&created.session_id, "", &prompt) => result.map_err(|error| error.to_string()),
                        }
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            _ => Err("未知执行器，未新建会话".into()),
        }
    };
    let (result, _) = tokio::join!(work, forward);
    finish(net, job, result).await;
    true
}

fn rebind_task_aide_session(task_id: &str, session_id: &str) -> Result<(), String> {
    let data = crate::data_dir().ok_or("缺少数据目录，无法改绑 AIDE 会话")?;
    rebind_task_aide_session_at(data, task_id, session_id)
}

fn rebind_task_aide_session_at(
    data: &std::path::Path,
    task_id: &str,
    session_id: &str,
) -> Result<(), String> {
    crate::dispatch_log::task::bind_aide(
        data,
        task_id,
        &[crate::aide::AideSession {
            session_id: session_id.to_string(),
            conclusion: String::new(),
            document_paths: Vec::new(),
        }],
    )
    .map_err(|error| format!("任务改绑 AIDE 会话失败：{error}"))?;
    crate::dispatch_log::task::add_external_link(
        data,
        task_id,
        rumi_core::protocol::TaskExternalLink {
            kind: "aide".into(),
            r#ref: session_id.to_string(),
            open: format!("rumi aide show {session_id} --since 0"),
            label: "AIDE 会话".into(),
        },
    )
    .map_err(|error| format!("任务 AIDE 外链更新失败：{error}"))?;
    Ok(())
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

pub(super) async fn bot_turn(
    agent: &str,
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
    let prompt = match if chat {
        Ok::<String, String>(asked.to_string())
    } else {
        bot_prompt(agent, job, asked)
    } {
        Ok(prompt) => prompt,
        Err(e) => {
            finish(net, job, Err(e)).await;
            return;
        }
    };
    let allow_tools = match resolve_rumi_tool_access(job, chat, seat_can_edit, seat_tools_enabled) {
        Ok(value) => value,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return;
        }
    };
    if allow_tools && job.rumi && !job.review && crate::repo_policy::is_repository_card(asked) {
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
            with_log(
                pin_prior(prompt, prior, stopped, &run_seen(side && !job.review, log)),
                job,
            )
        },
        if job.foreground {
            "foreground"
        } else if chat {
            "chat"
        } else if job.review {
            "review"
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

pub(super) fn chat_context(job: &JobReq) -> Option<bool> {
    if job.review || !job.images.is_empty() || !job.prior.is_empty() || !job.voice.is_empty() {
        return None;
    }
    let mut has_tasks = false;
    for line in &job.transcript {
        if line.from != crate::hub::TASK_FROM {
            continue;
        }
        let Ok(state) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return None;
        };
        if state["related_task"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        {
            return None;
        }
        has_tasks |= state["tasks"]
            .as_array()
            .is_none_or(|tasks| !tasks.is_empty());
    }
    Some(has_tasks)
}

pub(super) fn local_chat_candidate(job: &JobReq, asked: &str) -> bool {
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

pub(super) fn bot_prompt(agent: &str, job: &JobReq, asked: &str) -> Result<String, String> {
    let _ = agent;
    llm::prompt_for(
        agent,
        job.scope,
        &job.asker,
        asked,
        &job.transcript,
        (job.edit || job.task) && !job.foreground && !job.chat,
        false,
    )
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
    if let Ok(Some(request)) = crate::task_ops::ContinueRequest::decode(&job.text) {
        return Some(request.task_id);
    }
    crate::repo_policy::task_id_from_state(job.context_state.as_deref()).or_else(|| {
        crate::data_dir().and_then(|data| crate::dispatch_log::task::owner(data, &job.job_id))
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
    prepare_task_context(&mut opts, job);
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
            if let Ev::PromotePlan(update) = &ev {
                let _ = net2
                    .send(ClientMsg::PromoteTask {
                        job_id: meta.job_id.clone(),
                        items: update.items.clone(),
                        meta: update.meta.clone(),
                    })
                    .await;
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
    let (res, _) = tokio::join!(work, forward);
    let gateway_diag = gateway_diag.lock().ok().and_then(|mut slot| slot.take());
    (res, gateway_diag)
}

fn prepare_task_context(opts: &mut Opts, job: &JobReq) {
    let Some(state) = job.context_state.as_deref() else {
        return;
    };
    if opts.task_id.is_none() {
        opts.task_id = crate::repo_policy::task_id_from_state(Some(state));
    }
    let base = std::mem::take(&mut opts.prompt);
    opts.prompt = crate::dispatch_log::context::assemble(&base, state);
    if let Some(logged) = opts.prompt_log.take() {
        opts.prompt_log = Some(crate::dispatch_log::context::assemble(&logged, state));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_job() -> JobReq {
        JobReq {
            job_id: "fictional-job".into(),
            runner: "rumi".into(),
            scope: Scope::Room,
            asker: "fictional-user".into(),
            to: None,
            text: "hello".into(),
            mcp_config: None,
            images: Vec::new(),
            transcript: Vec::new(),
            edit: false,
            rumi: false,
            review: false,
            reissue: false,
            voice: String::new(),
            prior: String::new(),
            duty: String::new(),
            chat: false,
            task: false,
            foreground: false,
            cron: false,
            queued_ms: 0,
            context_state: None,
            execution_device: String::new(),
            execution_role: String::new(),
        }
    }

    #[test]
    fn attach_session_separates_chat_and_background_lane() {
        let mut chat = sample_job();
        chat.chat = true;
        let mut opts = packed(
            std::path::PathBuf::from("fictional-bin"),
            std::path::PathBuf::from("."),
            "hello".into(),
            "chat",
            None,
        );
        attach_session(&mut opts, &chat);
        assert_eq!(opts.history_key, "room");

        // 后台 lane（定时、任务执行、agent 派发）：每个 job 一条独立会话。
        let background = sample_job();
        let mut opts = packed(
            std::path::PathBuf::from("fictional-bin"),
            std::path::PathBuf::from("."),
            "hello".into(),
            "chat",
            None,
        );
        attach_session(&mut opts, &background);
        assert_eq!(opts.history_key, "bg-fictional-job");
        assert_ne!(opts.history_key, "room");

        // 交互 lane 的私信仍然共用本人和对方的私信线。
        let mut dm = sample_job();
        dm.chat = true;
        dm.scope = Scope::Dm;
        dm.to = Some("林秋白".into());
        let mut opts = packed(
            std::path::PathBuf::from("fictional-bin"),
            std::path::PathBuf::from("."),
            "hello".into(),
            "chat",
            None,
        );
        attach_session(&mut opts, &dm);
        assert!(opts.history_key.starts_with("dm-"), "{}", opts.history_key);
    }

    #[test]
    fn rebind_task_aide_session_updates_task_record() {
        let data = crate::test_util::scratch();
        let record = crate::dispatch_log::task::TaskRecord {
            id: "fictional-task".into(),
            ..Default::default()
        };
        crate::dispatch_log::task::save(&data, &record).unwrap();
        super::rebind_task_aide_session_at(&data, "fictional-task", "fictional-session").unwrap();
        let updated = crate::dispatch_log::task::load(&data, "fictional-task").unwrap();
        assert!(updated
            .aide_sessions
            .iter()
            .any(|session| session.session_id == "fictional-session"));
        assert!(updated.external_links.iter().any(|link| {
            link.kind == "aide"
                && link.r#ref == "fictional-session"
                && link.open == "rumi aide show fictional-session --since 0"
        }));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn packed_chat_defaults_to_tool_enabled() {
        let opts = packed(
            std::path::PathBuf::from("fictional-bin"),
            std::path::PathBuf::from("."),
            "hello".into(),
            "chat",
            None,
        );
        assert!(opts.allow_tools);
        assert!(
            packed(
                std::path::PathBuf::from("fictional-bin"),
                std::path::PathBuf::from("."),
                "hello".into(),
                "steer",
                None,
            )
            .allow_tools
                == false
        );
    }

    #[test]
    fn resolve_rumi_tool_access_keeps_chat_and_allows_foreground_task_tool() {
        let mut job = sample_job();
        assert_eq!(
            resolve_rumi_tool_access(&job, true, true, true).unwrap(),
            true
        );
        assert_eq!(
            resolve_rumi_tool_access(&job, true, true, false).unwrap(),
            false
        );
        job.foreground = true;
        assert_eq!(
            resolve_rumi_tool_access(&job, true, true, true).unwrap(),
            true
        );
    }
}
