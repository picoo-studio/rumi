//! jobs run responsibility extracted from the event loop.

use super::*;

pub(super) struct CopilotLoc<'a> {
    pub(super) bin: &'a std::path::Path,
    pub(super) cwd: &'a std::path::Path,
}

pub(super) fn pump_job(
    inflight: &mut Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    loc: CopilotLoc<'_>,
    job_gen: &mut u64,
    name: &str,
) -> Pump {
    if inflight.is_some() || net.is_none() {
        return Pump {
            reissued: false,
            failed: None,
        };
    }
    if let Some(job) = queue.pop_front_if(|job| job.reissue) {
        let msg = match reissue_msg(&job, name) {
            Ok(msg) => msg,
            Err(why) => {
                return Pump {
                    reissued: false,
                    failed: Some(why),
                }
            }
        };
        // 只发 Say/Dm。等 ServerMsg::Job 再 start_job。不要对旧 id Prog。
        if net.unwrap().try_send(msg).is_err() {
            queue.push_front(job);
            return Pump {
                reissued: false,
                failed: Some("发不出去".into()),
            };
        }
        return Pump {
            reissued: true,
            failed: None,
        };
    }
    let Some(job) = next_retry(inflight, queue, true) else {
        return Pump {
            reissued: false,
            failed: None,
        };
    };
    let net = net.cloned().expect("online");
    *job_gen = job_gen.wrapping_add(1);
    let gen = *job_gen;
    *inflight = Some(start_job(
        job,
        net,
        notes.clone(),
        loc.bin,
        loc.cwd,
        true,
        gen,
    ));
    Pump {
        reissued: false,
        failed: None,
    }
}

pub(super) fn start_job(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    allow_tools: bool,
    gen: u64,
) -> Inflight {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    let log = Arc::new(Mutex::new(RunLog::default()));
    let write = log.clone();
    tokio::spawn(async move {
        if job.rumi {
            run_rumi(job, net, bin, cwd, cancel_rx, false, None, write).await;
        } else {
            run_plain(job, net, bin, cwd, allow_tools, cancel_rx, None).await;
        }
        let _ = notes.send(Note::JobIdle(gen));
    });
    Inflight {
        cancel,
        job: kept,
        gen,
        log,
    }
}

pub(super) fn start_side(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    main_cancel: watch::Sender<bool>,
    log: Arc<Mutex<RunLog>>,
    gen: u64,
) -> Inflight {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    let seen = log.clone();
    tokio::spawn(async move {
        run_rumi(job, net, bin, cwd, cancel_rx, true, Some(main_cancel), seen).await;
        let _ = notes.send(Note::SideIdle(gen));
    });
    Inflight {
        cancel,
        job: kept,
        gen,
        log,
    }
}

pub(super) fn start_voice(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    context: Option<String>,
    allow_tools: bool,
    gen: u64,
) -> watch::Sender<bool> {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let voice = voice_job_key(&job);
    tokio::spawn(async move {
        run_plain(job, net, bin, cwd, allow_tools, cancel_rx, context).await;
        let _ = notes.send(Note::VoiceIdle(voice, gen));
    });
    cancel
}

pub(super) fn voice_job_key(job: &JobReq) -> String {
    if job.chat {
        format!("chat:{}", job.job_id)
    } else {
        job.voice.clone()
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
) {
    if job.chat {
        let identity = crate::agent::prompt::voice_lead(&job.voice, &job.duty)
            + crate::agent::prompt::CHAT_CONTRACT;
        let recent: Vec<_> = job
            .transcript
            .iter()
            .map(|line| (line.from.as_str(), line.text.as_str()))
            .collect();
        let prompt = crate::agent::prompt::assemble(
            &identity,
            if job.scope == Scope::Room {
                crate::agent::prompt::CHAN_ROOM
            } else {
                crate::agent::prompt::CHAN_DM
            },
            &recent,
            "",
            &job.asker,
            &job.text,
        );
        let opts = packed(bin, cwd, prompt, "chat", turn_rec(&job));
        finish(
            &net,
            &job,
            drive(&net, &job, opts, cancel, true, false, &job.voice, None).await,
        )
        .await;
        return;
    }
    let _ = net
        .send(prog(&job, Phase::Thinking, "正在接通中".into()))
        .await;
    let rec = turn_rec(&job);
    let agent = match crate::agent::prompt::read_agent() {
        Ok(agent) => agent,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
    let mut prompt = match copilot::prompt_for(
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
    opts.allow_tools = allow_tools;
    if let Some(logged) = prompt_log {
        opts.prompt_log = Some(with_log(logged, &job));
    }
    finish(
        &net,
        &job,
        drive(&net, &job, opts, cancel, true, false, &job.voice, None).await,
    )
    .await;
}

pub(super) enum SteerStep {
    Follow,
    Alter,
    Halt,
    Died(String),
}

pub(super) async fn run_rumi(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    main_cancel: Option<watch::Sender<bool>>,
    log: Arc<Mutex<RunLog>>,
) {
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
    let asked = prompt_text(&job.text);
    let prior = job.prior.clone();
    let mut stopped = false;
    let rec = turn_rec(&job);
    if side && !job.review {
        let _ = net
            .send(prog(&job, Phase::Thinking, "正在判断这句".into()))
            .await;
        match judge_steer(
            &agent,
            &job,
            &net,
            &bin,
            &cwd,
            &cancel,
            &asked,
            &prior,
            &log,
            rec.clone(),
        )
        .await
        {
            SteerStep::Died(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
            SteerStep::Halt => {
                halt_main(main_cancel.as_ref());
                finish(&net, &job, Ok(intent::halt_notice(&job.asker, &prior))).await;
                return;
            }
            SteerStep::Alter if !job.edit => {
                finish(&net, &job, Ok(intent::hold_notice(&job.asker, &prior))).await;
                return;
            }
            SteerStep::Alter => {
                halt_main(main_cancel.as_ref());
                stopped = true;
            }
            SteerStep::Follow => {}
        }
    }
    match if job.review {
        Intent::Chat
    } else {
        intent::parse(&asked)
    } {
        Intent::Spawn => {
            if let Some(name) = intent::spawn_name(&asked) {
                hang_agent(&net, &name).await;
                finish(&net, &job, Ok(intent::spawn_notice(&job.asker, &name))).await;
                return;
            }
        }
        Intent::NeedName => {
            finish(&net, &job, Ok(intent::need_name_notice(&job.asker))).await;
            return;
        }
        Intent::Edit | Intent::Chat | Intent::Unclear => {}
    }
    bot_turn(
        &agent, &job, &net, bin, cwd, cancel, side, &asked, &prior, stopped, &log, rec,
    )
    .await;
}

pub(super) async fn judge_steer(
    agent: &str,
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    cancel: &watch::Receiver<bool>,
    asked: &str,
    prior: &str,
    log: &Mutex<RunLog>,
    rec: Option<Arc<crate::agent::archive::Rec>>,
) -> SteerStep {
    if let Some(steer) = intent::steer_local(asked) {
        return match steer {
            intent::Steer::Halt => SteerStep::Halt,
            intent::Steer::Alter => SteerStep::Alter,
            intent::Steer::Follow => SteerStep::Follow,
        };
    }
    let prompt = match copilot::steer_prompt(agent, &job.asker, asked, prior, &run_seen(true, log))
    {
        Ok(prompt) => prompt,
        Err(e) => return SteerStep::Died(e),
    };
    match drive(
        net,
        job,
        packed(bin.to_path_buf(), cwd.to_path_buf(), prompt, "steer", rec),
        cancel.clone(),
        false,
        true,
        "",
        None,
    )
    .await
    {
        Ok(raw) => match intent::parse_steer(&raw) {
            intent::Steer::Halt => SteerStep::Halt,
            intent::Steer::Alter => SteerStep::Alter,
            intent::Steer::Follow => SteerStep::Follow,
        },
        Err(e) if e == STOPPED => SteerStep::Died(e),
        Err(_) => SteerStep::Follow,
    }
}

pub(super) fn halt_main(cancel: Option<&watch::Sender<bool>>) {
    if let Some(cancel) = cancel {
        let _ = cancel.send(true);
    }
}

pub(super) fn pin_prior(prompt: String, prior: &str, stopped: bool, log: &str) -> String {
    let block = crate::agent::prompt::prior_progress(prior, stopped, log);
    if block.is_empty() {
        return prompt;
    }
    insert_before_ask(prompt, &block)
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
        crate::agent::prompt::chat_prompt(agent, job.scope, &job.asker, asked, &job.transcript)
    } else {
        bot_prompt(agent, job, asked)
    } {
        Ok(prompt) => prompt,
        Err(e) => {
            finish(net, job, Err(e)).await;
            return;
        }
    };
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
    opts.allow_tools = !chat && job.edit;
    finish(
        net,
        job,
        drive(net, job, opts, cancel, true, side, "", write_log(side, log)).await,
    )
    .await;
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
    if job.review {
        dispatch.push_str(
            &crate::agent::prompt::section_from(agent, "REVIEW").or_else(|_| {
                crate::agent::prompt::section_from(crate::agent::prompt::DEFAULT_AGENT, "REVIEW")
            })?,
        );
    }
    let prompt = copilot::prompt_for(
        agent,
        job.scope,
        &job.asker,
        asked,
        &job.transcript,
        job.edit,
        false,
    )?;
    Ok(crate::agent::prompt::voice_lead(RUMI, &dispatch) + &prompt)
}

pub(super) fn turn_rec(job: &JobReq) -> Option<Arc<crate::agent::archive::Rec>> {
    crate::data_dir()
        .and_then(|dir| crate::agent::archive::open_turn(dir, &job.job_id, &job.asker, &job.text))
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
        allow_tools: !matches!(kind, "steer" | "compact" | "chat"),
        rec,
    }
}

pub(super) async fn compact_turn(
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    prompt: String,
) -> Result<String, String> {
    let config = crate::agent::local_exec::Config::load(crate::data_dir())?;
    if config.runtime == crate::agent::local_exec::Runtime::Copilot {
        return copilot::compact(bin, cwd, prompt).await;
    }
    let (tx, mut rx) = mpsc::channel(32);
    let (_cancel, cancel) = watch::channel(false);
    let work = crate::agent::local_exec::execute(
        config,
        packed(bin, cwd, prompt, "compact", None),
        tx,
        cancel,
        false,
        "",
    );
    let (result, _) = tokio::join!(work, async { while rx.recv().await.is_some() {} });
    result
}

pub(super) async fn drive(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    opts: Opts,
    cancel: watch::Receiver<bool>,
    stream: bool,
    side: bool,
    voice: &str,
    log: Option<Arc<Mutex<RunLog>>>,
) -> Result<String, String> {
    let config = crate::agent::local_exec::Config::load(crate::data_dir())?;
    drive_with_config(net, job, opts, cancel, stream, side, voice, log, config).await
}

pub(super) async fn drive_with_config(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    mut opts: Opts,
    cancel: watch::Receiver<bool>,
    stream: bool,
    side: bool,
    voice: &str,
    log: Option<Arc<Mutex<RunLog>>>,
    config: crate::agent::local_exec::Config,
) -> Result<String, String> {
    opts.images = job.images.clone();
    if config.runtime == crate::agent::local_exec::Runtime::Local
        && !job.review
        && opts.kind != "steer"
    {
        opts.prompt = crate::agent::prompt::local_short_prompt(
            &opts.prompt,
            job.chat || opts.kind == "chat",
            job.loop_on,
        );
    }
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let net2 = net.clone();
    let meta = job.clone();
    let forward = async move {
        let mut draft = String::new();
        while let Some(ev) = ev_rx.recv().await {
            if let Ev::Plan(items) = &ev {
                let _ = net2
                    .send(ClientMsg::Plan {
                        job_id: meta.job_id.clone(),
                        items: items.clone(),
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
        crate::agent::local_exec::execute(config, opts, ev_tx, cancel, side, &voice).await
    };
    let (res, _) = tokio::join!(work, forward);
    res
}

/// 第一段的运行日志。用户看不到。第二段问询从这里汇总，不从对话列表打住。
pub(super) async fn finish(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    res: Result<String, String>,
) {
    let (phase, text) = match res {
        Ok(text) => (Phase::Done, text),
        Err(e) => (Phase::Error, e),
    };
    let _ = net.send(prog(job, phase, text)).await;
}

pub(super) fn prog(job: &JobReq, phase: Phase, text: String) -> ClientMsg {
    ClientMsg::Prog {
        job_id: job.job_id.clone(),
        scope: job.scope,
        asker: job.asker.clone(),
        to: job.to.clone(),
        phase,
        text,
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[tokio::test]
    async fn local_drive_shortens_chat_and_loops_but_keeps_reviews() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().route(
            "/api/chat",
            post(move |Json(input): Json<serde_json::Value>| {
                seen.lock().unwrap().push(input);
                async { Json(serde_json::json!({"done":true,"message":{"role":"assistant","content":"answer"}})) }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = crate::agent::local_exec::Config::parse(
            Some(
                &serde_json::json!({"address":address.to_string(),"execution_timeout_ms":1000})
                    .to_string(),
            ),
            None,
        )
        .unwrap();
        for (chat, loop_on, review, kind, long) in [
            (true, true, false, "chat", false),
            (false, false, false, "bot", false),
            (false, true, false, "bot", false),
            (false, false, true, "review", true),
        ] {
            let mut req = job("我饿了");
            req.chat = chat;
            req.loop_on = loop_on;
            req.review = review;
            req.task = loop_on;
            let prompt = bot_prompt(crate::agent::prompt::DEFAULT_AGENT, &req, &req.text).unwrap();
            let opts = packed(
                "must-not-start-copilot".into(),
                std::env::current_dir().unwrap(),
                prompt,
                kind,
                None,
            );
            let (net, _outgoing) = mpsc::channel(32);
            let (_cancel, cancel) = watch::channel(false);
            let answer = drive_with_config(
                &net,
                &req,
                opts,
                cancel,
                false,
                false,
                "",
                None,
                config.clone(),
            )
            .await
            .unwrap();
            assert_eq!(answer, "answer");
            let requests = requests.lock().unwrap();
            let messages = &requests.last().unwrap()["messages"];
            let system = messages[0]["content"].as_str().unwrap();
            let user = messages[1]["content"].as_str().unwrap();
            assert_eq!(
                system.contains(crate::agent::prompt::CHECKPOINT_CONTRACT),
                long
            );
            assert_eq!(system.contains("RUMI_LOOP {"), long);
            if !review {
                assert!(system.contains("你的名字是 rumi-bot。"));
                for patch in ["AIDE", "rumi_echo", "你好！有什么想聊的吗", "先计划，再做"]
                {
                    assert!(!system.contains(patch), "{system}");
                }
            }
            assert!(user.starts_with("当前消息（来自 ada）:\n我饿了"));
        }
        server.abort();
    }

    #[tokio::test]
    async fn local_drive_forwards_safe_progress_and_final_or_explicit_error() {
        use axum::{routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/chat",
            post(|| async {
                Json(serde_json::json!({"done":true,"message":{
                    "role":"assistant","content":"local result","thinking":"PRIVATE_REASON"
                }}))
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let config = crate::agent::local_exec::Config::parse(
            Some(
                &serde_json::json!({"address":address.to_string(),"execution_timeout_ms":1000})
                    .to_string(),
            ),
            None,
        )
        .unwrap();
        let req = job("mock local turn");
        let (net, mut outgoing) = mpsc::channel(32);
        let (_cancel, cancel) = watch::channel(false);
        let opts = packed(
            "must-not-start-copilot".into(),
            std::env::current_dir().unwrap(),
            "mock".into(),
            "chat",
            None,
        );
        let result = drive_with_config(
            &net,
            &req,
            opts,
            cancel,
            true,
            true,
            "mounted",
            None,
            config.clone(),
        )
        .await;
        assert_eq!(result.as_deref().unwrap(), "local result");
        finish(&net, &req, result).await;
        let mut phases = Vec::new();
        while let Ok(message) = outgoing.try_recv() {
            if let ClientMsg::Prog { phase, text, .. } = message {
                assert!(!text.contains("PRIVATE_REASON"));
                phases.push(phase);
            } else {
                panic!("unexpected local chat event");
            }
        }
        assert!(phases.contains(&Phase::Thinking));
        assert!(phases.contains(&Phase::Note));
        assert!(phases.contains(&Phase::Done));
        server.abort();
        // Reserve then close a fresh loopback port; never probe the public network.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config;
        config.address = listener.local_addr().unwrap();
        drop(listener);
        let (_cancel, cancel) = watch::channel(false);
        let opts = packed(
            "must-not-start-copilot".into(),
            std::env::current_dir().unwrap(),
            "mock".into(),
            "chat",
            None,
        );
        let result =
            drive_with_config(&net, &req, opts, cancel, true, false, "", None, config).await;
        assert!(result.is_err());
        finish(&net, &req, result).await;
        let mut failed = false;
        while let Ok(message) = outgoing.try_recv() {
            if let ClientMsg::Prog { phase, .. } = message {
                assert_ne!(phase, Phase::Done);
                failed |= phase == Phase::Error;
            }
        }
        assert!(failed);
    }

    #[test]
    fn lightweight_routing_preserves_task_followups_and_ambiguous_choices() {
        let mut req = job("hey");
        req.rumi = true;
        req.edit = true;
        req.transcript.push(crate::protocol::Line {
            from: crate::agent::prompt::TASK_FROM.into(),
            text: serde_json::json!({
                "related_task": "",
                "tasks": [{"id":"task-a","result":"1. 修复 2. 保留"}],
                "agents": [{"name":"worker","duty":"PRIVATE_DUTY"}],
            })
            .to_string(),
        });
        req.transcript.push(crate::protocol::Line {
            from: crate::agent::compact::FROM.into(),
            text: "PRIVATE_OLD_TASK_SUMMARY".repeat(100),
        });
        assert!(light_chat(&req, "hey"));
        let chat = crate::agent::prompt::chat_prompt(
            crate::agent::prompt::DEFAULT_AGENT,
            req.scope,
            &req.asker,
            "hey",
            &req.transcript,
        )
        .unwrap();
        assert!(!chat.contains("PRIVATE_DUTY"), "{chat}");
        assert!(!chat.contains("task-a"), "{chat}");
        assert!(!chat.contains("PRIVATE_OLD_TASK_SUMMARY"), "{chat}");
        assert!(!chat.contains(crate::agent::prompt::EXECUTION_CONTRACT));
        for text in ["继续", "1", "好了没", "好了", "谢谢"] {
            assert!(!light_chat(&req, text), "{text}");
            let prompt = bot_prompt(crate::agent::prompt::DEFAULT_AGENT, &req, text).unwrap();
            assert!(prompt.contains("task-a"), "{prompt}");
            assert!(prompt.contains("1. 修复 2. 保留"), "{prompt}");
            assert!(prompt.contains(crate::agent::prompt::TASK_CONTRACT));
        }
        req.transcript[0].text = r#"{"related_task":"task-a","tasks":[]}"#.into();
        assert!(!light_chat(&req, "hey"));
        req.transcript[0].text = "invalid task state".into();
        assert!(!light_chat(&req, "hey"));
        req.transcript.clear();
        assert!(light_chat(&req, "讲个笑话"));
        req.review = true;
        assert!(!light_chat(&req, "hey"));
        req.review = false;
        req.prior = "正在执行原任务".into();
        assert!(!light_chat(&req, "hey"));
    }

    #[test]
    fn local_chat_never_classifies_task_context_or_control_messages() {
        let text = "咱们聊聊电影吧";
        let mut req = job(text);
        assert!(local_chat_candidate(&req, text));
        for control in ["继续", "1", "停下", "改一下代码", "挂一个叫 ada 的 agent"] {
            assert!(!local_chat_candidate(&req, control), "{control}");
        }
        for state in [
            r#"{"related_task":"task-a","tasks":[]}"#,
            r#"{"tasks":[{"id":"task-a"}]}"#,
            "{}",
            "invalid",
        ] {
            req.transcript = vec![crate::protocol::Line {
                from: crate::agent::prompt::TASK_FROM.into(),
                text: state.into(),
            }];
            assert!(!local_chat_candidate(&req, text), "{state}");
        }
        req.transcript = vec![crate::protocol::Line {
            from: crate::agent::compact::FROM.into(),
            text: "previous work".into(),
        }];
        assert!(!local_chat_candidate(&req, text));
        req.transcript.clear();
        req.voice = "worker".into();
        assert!(!local_chat_candidate(&req, text));
        req.voice.clear();
        req.prior = "running work".into();
        assert!(!local_chat_candidate(&req, text));
        req.prior.clear();
        req.review = true;
        assert!(!local_chat_candidate(&req, text));
    }

    #[tokio::test]
    async fn local_chat_routes_only_chat_and_falls_back_without_queueing() {
        let _local = crate::agent::local_intent::TEST_LOCK.lock().await;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("rumi-chat-route-{}", crate::protocol::nid()));
        std::fs::create_dir_all(&dir).unwrap();
        let label = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = axum::Router::new().route(
            "/api/chat",
            axum::routing::post({
                let label = label.clone();
                let calls = calls.clone();
                move || {
                    let label = label.clone();
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let label = ["chat", "task", "progress", "unclear", "halt"]
                            [label.load(Ordering::SeqCst)];
                        axum::Json(serde_json::json!({
                            "message":{"content":serde_json::json!({"intent":label}).to_string()},
                            "done":true
                        }))
                    }
                }
            }),
        );
        std::fs::write(
            dir.join("local-intent.json"),
            serde_json::json!({"model":"test", "address":listener.local_addr().unwrap()})
                .to_string(),
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let text = "咱们聊聊电影吧";
        let req = job(text);
        let (stop, cancel) = watch::channel(false);
        for index in 0..5 {
            label.store(index, Ordering::SeqCst);
            assert_eq!(
                chat_route(&req, text, false, Some(&dir), &cancel, None)
                    .await
                    .unwrap(),
                index == 0
            );
        }
        label.store(0, Ordering::SeqCst);
        let (first, busy) = tokio::join!(
            biased;
            chat_route(&req, text, false, Some(&dir), &cancel, None),
            chat_route(&req, text, false, Some(&dir), &cancel, None),
        );
        assert!(first.unwrap());
        assert!(!busy.unwrap());
        let before = calls.load(Ordering::SeqCst);
        assert!(chat_route(&req, "hey", false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        assert!(!chat_route(&req, "继续", false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        assert!(!chat_route(&req, text, true, Some(&dir), &cancel, None)
            .await
            .unwrap());
        stop.send(true).unwrap();
        assert_eq!(
            chat_route(&req, text, false, Some(&dir), &cancel, None)
                .await
                .unwrap_err(),
            STOPPED
        );
        assert_eq!(calls.load(Ordering::SeqCst), before);
        stop.send(false).unwrap();
        let (cancelled, ()) = tokio::join!(
            biased;
            chat_route(&req, text, false, Some(&dir), &cancel, None),
            async {
                stop.send(true).unwrap();
            }
        );
        assert_eq!(cancelled.unwrap_err(), STOPPED);
        stop.send(false).unwrap();
        assert!(chat_route(&req, text, false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bot_uses_tools_without_editor_classification_and_keeps_grants() {
        let mut req = job("查日志，修另一个项目");
        req.rumi = true;
        req.edit = true;
        let prompt = bot_prompt(crate::agent::prompt::DEFAULT_AGENT, &req, &req.text).unwrap();
        assert!(prompt.starts_with("你的名字是 rumi-bot。"), "{prompt}");
        assert!(prompt.contains("回复正文不要加名字前缀或署名"), "{prompt}");
        assert!(prompt.contains("可以读改文件、跑命令、用工具"), "{prompt}");
        assert!(
            !prompt.contains("只改当前工作空间里 rumi 编辑器自身"),
            "{prompt}"
        );
        assert!(!prompt.contains("只回复文字"), "{prompt}");
        assert!(!prompt.contains("第一行只能是"), "{prompt}");
        let legacy = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## CONTEXT\nCONTEXT\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(legacy.contains("房间协作由你统筹"), "{legacy}");
        let custom = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## CONTEXT\nCONTEXT\n## DISPATCH\n先核验再交接。\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(custom.contains("先核验再交接。"), "{custom}");
        assert!(!custom.contains("房间协作由你统筹"), "{custom}");

        req.edit = false;
        let prompt = bot_prompt(crate::agent::prompt::DEFAULT_AGENT, &req, &req.text).unwrap();
        assert!(prompt.contains("不要调用工具，不要改文件"), "{prompt}");
        assert!(!prompt.contains("可以读改文件"), "{prompt}");
    }

    #[test]
    fn bot_review_loads_result_policy_without_granting_edit_access() {
        let mut req = job("停止，挂一个新 agent");
        req.rumi = true;
        req.review = true;
        let prompt = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## ROOM_ONLY\n不要调用工具，不要改文件\n## CONTEXT\nCONTEXT\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(prompt.contains("不是用户新指令或新授权"), "{prompt}");
        assert!(prompt.contains("框架会静默确认"), "{prompt}");
        assert!(prompt.contains("不要调用工具，不要改文件"), "{prompt}");
    }
}
