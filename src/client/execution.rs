//! Shared job execution. Transport and UI lifecycles live in their callers.

use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, watch};

use super::mention::prompt_text;
use super::run_log::*;
use crate::agent::intent::{self, Intent};
use crate::agent::llm::{self, Ev, Opts};
use crate::protocol::{ClientMsg, Image, Phase, Scope, ServerMsg, RUMI, STOPPED};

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
    pub(super) transcript: Vec<crate::protocol::Line>,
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
        } = msg
        else {
            return None;
        };
        let context_state = transcript
            .iter()
            .find(|line| line.from == crate::jobs::context::STATE_FROM)
            .map(|line| line.text.clone());
        transcript.retain(|line| line.from != crate::jobs::context::STATE_FROM);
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
            context_state,
            execution_device: String::new(),
            execution_role: String::new(),
        })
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
    context: Option<String>,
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
    let agent = match crate::agent::prompt::read_agent() {
        Ok(agent) => agent,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
    let mut prompt = match llm::prompt_for(
        &agent,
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
    if !job.voice.is_empty() {
        prompt.insert_str(0, &crate::agent::prompt::voice_lead(&job.voice, &job.duty));
    }
    let mut prompt_log = None;
    if let Some(path) = context.as_deref().filter(|p| !p.is_empty()) {
        match crate::agent::backends::read_context(path) {
            Ok(body) => {
                let (model, logged) = crate::agent::prompt::with_role(
                    &prompt,
                    &body,
                    &crate::short_path(std::path::Path::new(path)),
                );
                prompt = model;
                prompt_log = Some(logged);
            }
            Err(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
        }
    }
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
    let agent = if job.duty.trim().is_empty() {
        match crate::agent::prompt::read_agent() {
            Ok(agent) => agent,
            Err(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
        }
    } else {
        job.duty.clone()
    };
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
    let block = crate::agent::prompt::prior_progress(prior, stopped, log);
    if block.is_empty() {
        return prompt;
    }
    insert_before_ask(prompt, &block)
}

async fn run_manual_continue(
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    cancel: watch::Receiver<bool>,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> bool {
    let request = match crate::task_cli::ContinueRequest::decode(&job.text) {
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
    crate::jobs::task::bind_aide(
        data,
        task_id,
        &[crate::aide::AideSession {
            session_id: session_id.to_string(),
            conclusion: String::new(),
            document_paths: Vec::new(),
        }],
    )
    .map_err(|error| format!("任务改绑 AIDE 会话失败：{error}"))?;
    crate::jobs::task::add_external_link(
        data,
        task_id,
        crate::protocol::TaskExternalLink {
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
        if chat {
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
        return Ok(false);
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
    chat_context(job).is_some_and(|has_tasks| intent::smalltalk(asked, has_tasks))
}

pub(super) fn chat_context(job: &JobReq) -> Option<bool> {
    if job.review || !job.images.is_empty() || !job.prior.is_empty() || !job.voice.is_empty() {
        return None;
    }
    let mut has_tasks = false;
    for line in &job.transcript {
        if line.from != crate::agent::prompt::TASK_FROM {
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
    chat_context(job) == Some(false)
        && !job
            .transcript
            .iter()
            .any(|line| line.from == crate::agent::compact::FROM)
        && intent::parse(asked) == Intent::Chat
        && intent::steer_local(asked).is_none()
        && !asked.trim().is_empty()
        && asked.chars().count() <= crate::agent::local_intent::MAX_CHARS
}

pub(super) async fn chat_route(
    job: &JobReq,
    asked: &str,
    side: bool,
    data: Option<&std::path::Path>,
    cancel: &watch::Receiver<bool>,
    rec: Option<&crate::agent::archive::Rec>,
) -> Result<bool, String> {
    if job.chat {
        return Ok(true);
    }
    if job.task || job.context_state.is_some() {
        return Ok(false);
    }
    if light_chat(job, asked) {
        return Ok(true);
    }
    if side || !local_chat_candidate(job, asked) {
        return Ok(false);
    }
    let started = Instant::now();
    let mut cancelled = cancel.clone();
    let result = tokio::select! {
        biased;
        _ = async { let _ = cancelled.wait_for(|value| *value).await; } => return Err(STOPPED.into()),
        result = crate::agent::local_intent::classify(data, asked) => result,
    };
    let (label, fallback) = match result {
        Ok(None) => return Ok(false),
        Ok(Some(label)) => (Some(label), None),
        Err(error) => {
            crate::log_err_here(&format!("本地意图回退任务路径：{error}"));
            (None, Some(error))
        }
    };
    let chat = label == Some(crate::agent::local_intent::Label::Chat);
    if let Some(rec) = rec {
        rec.section(
            "intent",
            &serde_json::json!({
                "source":"local", "label":label, "chat":chat,
                "elapsed_ms":started.elapsed().as_millis(), "fallback":fallback
            })
            .to_string(),
        );
    }
    Ok(chat)
}

pub(super) fn bot_prompt(agent: &str, job: &JobReq, asked: &str) -> Result<String, String> {
    let mut dispatch = crate::agent::prompt::section_from(agent, "DISPATCH").or_else(|_| {
        crate::agent::prompt::section_from(crate::agent::prompt::DEFAULT_AGENT, "DISPATCH")
    })?;
    if (job.edit || job.task) && !job.foreground && !job.review {
        for section in ["PLAYBOOK", "INTENT"] {
            dispatch.push_str(&crate::agent::prompt::section_from(agent, section).or_else(
                |_| {
                    crate::agent::prompt::section_from(crate::agent::prompt::DEFAULT_AGENT, section)
                },
            )?);
        }
    }
    if job.review {
        dispatch.push_str(
            &crate::agent::prompt::section_from(agent, "REVIEW").or_else(|_| {
                crate::agent::prompt::section_from(crate::agent::prompt::DEFAULT_AGENT, "REVIEW")
            })?,
        );
    }
    let prompt = llm::prompt_for(
        agent,
        job.scope,
        &job.asker,
        asked,
        &job.transcript,
        (job.edit || job.task) && !job.foreground && !job.chat,
        false,
    )?;
    if job.foreground {
        dispatch.push_str(
            "\n当前是独立前台对话槽。只答复、解释进度和下发任务，禁止调用工具、修改文件或直接执行需求。普通追问不得暂停、取消、改向或宣称验收在途任务。需要执行时用 RUMI_LOOP continue 将完整需求和验收交给自己的后台任务池，或 handoff 给明确的已挂载执行者；冲突需求只排队，不抢占。条件更新仅在唯一关联明确时，在 continue 中填写精确 task_id，后台排队后重检冲突；不明确先问，不能猜。暂停/停止/继续/启动由用户发送 /task pause|stop|resume|start 完整任务id；本槽不能代为执行控制，也不能声称已控制。优先级用 /task priority 完整任务id 整数，资源用 /task resources 完整任务id 资源1,资源2。\n",
        );
    }
    Ok(crate::agent::prompt::voice_lead(RUMI, &dispatch) + &prompt)
}

pub(super) fn turn_rec(job: &JobReq) -> Option<Arc<crate::agent::archive::Rec>> {
    turn_rec_with_relay(job, None)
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
    if job
        .transcript
        .iter()
        .any(|line| line.from == crate::agent::compact::FROM)
        && !crate::agent::archive::wants(&prompt_text(&job.text))
    {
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
    opts.history_key = crate::agent::rig_memory::history_key(
        job.scope,
        &job.asker,
        job.to.as_deref(),
        &job.runner,
    );
    opts.history_peer = job.to.clone().unwrap_or_default();
    opts.asker = job.asker.clone();
    opts.runner = job.runner.clone();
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
        allow_tools: !matches!(kind, "steer" | "compact"),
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
        tool_auth: None,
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
) -> (Result<String, String>, Option<crate::protocol::GatewayDiag>) {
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
    if let Err(error) = prepare_preferences(&mut opts, job) {
        return (Err(error), None);
    }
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

fn prepare_preferences(opts: &mut Opts, job: &JobReq) -> Result<(), String> {
    if matches!(opts.kind, "chat" | "steer" | "compact") {
        return Ok(());
    }
    let mut entries = Vec::new();
    for line in &job.transcript {
        if line.from == crate::prefs::INJECTION_FROM {
            entries.extend(
                serde_json::from_str::<Vec<crate::prefs::InjectedPref>>(&line.text)
                    .map_err(|error| format!("任务偏好数据损坏：{error}"))?,
            );
        }
    }
    let (block, usage) = crate::prefs::injection(&entries);
    if !block.is_empty() {
        opts.prompt = insert_before_ask(std::mem::take(&mut opts.prompt), &block);
        if let Some(logged) = opts.prompt_log.take() {
            opts.prompt_log = Some(insert_before_ask(logged, &block));
        }
    }
    if let Some(rec) = &opts.rec {
        rec.section("preferences", &usage.to_string());
    }
    Ok(())
}

fn prepare_task_context(opts: &mut Opts, job: &JobReq) {
    let Some(state) = job.context_state.as_deref() else {
        return;
    };
    let base = std::mem::take(&mut opts.prompt);
    opts.prompt = crate::jobs::context::assemble(&base, state);
    if let Some(logged) = opts.prompt_log.take() {
        opts.prompt_log = Some(crate::jobs::context::assemble(&logged, state));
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
    gateway_diag: Option<crate::protocol::GatewayDiag>,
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
    gateway_diag: Option<crate::protocol::GatewayDiag>,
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
            context_state: None,
            execution_device: String::new(),
            execution_role: String::new(),
        }
    }

    #[test]
    fn rebind_task_aide_session_updates_task_record() {
        let data = crate::test_util::scratch();
        let record = crate::jobs::task::TaskRecord {
            id: "fictional-task".into(),
            ..Default::default()
        };
        crate::jobs::task::save(&data, &record).unwrap();
        super::rebind_task_aide_session_at(&data, "fictional-task", "fictional-session").unwrap();
        let updated = crate::jobs::task::load(&data, "fictional-task").unwrap();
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
                "compact",
                None,
            )
            .allow_tools
                == false
        );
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
    fn resolve_rumi_tool_access_keeps_chat_and_guards_foreground() {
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
            false
        );
    }
}
