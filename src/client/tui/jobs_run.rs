//! TUI lifecycle adapters around the shared execution engine.

use super::*;

pub(super) struct CopilotLoc<'a> {
    pub(super) bin: &'a std::path::Path,
    pub(super) cwd: &'a std::path::Path,
}

pub(super) fn background_count(
    inflight: &Option<Inflight>,
    backgrounds: &HashMap<String, Inflight>,
) -> usize {
    backgrounds.len() + usize::from(inflight.as_ref().is_some_and(|job| !job.job.foreground))
}

/// 本机还能不能再起一个后台任务：上限来自配置生效值，不再拿常量当门禁。
pub(super) fn background_room(count: usize, limit: usize) -> bool {
    count < limit
}

pub(super) fn pump_backgrounds(
    inflight: &Option<Inflight>,
    backgrounds: &mut HashMap<String, Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    loc: CopilotLoc<'_>,
    job_gen: &mut u64,
    limit: usize,
) {
    let Some(net) = net.cloned() else {
        return;
    };
    while background_room(background_count(inflight, backgrounds), limit) {
        let Some(index) = queue.iter().position(|job| !job.foreground && !job.reissue) else {
            return;
        };
        let Some(job) = queue.remove(index) else {
            return;
        };
        *job_gen = job_gen.wrapping_add(1);
        let gen = *job_gen;
        let id = job.job_id.clone();
        let running = start_job(job, net.clone(), notes.clone(), loc.bin, loc.cwd, true, gen);
        backgrounds.insert(id, running);
    }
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
    *inflight = Some(start_job(
        job,
        net,
        notes.clone(),
        loc.bin,
        loc.cwd,
        true,
        *job_gen,
    ));
    Pump {
        reissued: false,
        failed: None,
    }
}

fn attach_tui_identity(
    mut job: crate::client::execution::JobReq,
) -> crate::client::execution::JobReq {
    if job.execution_device.is_empty() {
        if let Some(data) = crate::data_dir() {
            job.execution_device = crate::client::device::stable_device(data);
        }
    }
    if job.execution_role.is_empty() {
        job.execution_role = "tui".into();
    }
    job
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
    let job = attach_tui_identity(job);

    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    let log = Arc::new(Mutex::new(RunLog::default()));
    let write = log.clone();
    tokio::spawn(async move {
        if job.rumi {
            run_rumi(
                job,
                net,
                bin,
                cwd,
                cancel_rx,
                false,
                allow_tools,
                allow_tools,
                write,
                None,
            )
            .await;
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
    log: Arc<Mutex<RunLog>>,
    gen: u64,
) -> Inflight {
    let job = attach_tui_identity(job);

    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    let seen = log.clone();
    tokio::spawn(async move {
        run_rumi(job, net, bin, cwd, cancel_rx, true, true, true, seen, None).await;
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
    allow_tools: bool,
    gen: u64,
) -> watch::Sender<bool> {
    let job = attach_tui_identity(job);

    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let voice = voice_job_key(&job);
    tokio::spawn(async move {
        run_plain(job, net, bin, cwd, allow_tools, cancel_rx, None).await;
        let _ = notes.send(Note::VoiceIdle(voice, gen));
    });
    cancel
}

pub(super) fn voice_job_key(job: &JobReq) -> String {
    job.job_id.clone()
}

pub(super) const JOB_HEARTBEAT_ACTION: &str = "job_heartbeat";

/// hub 判活用 `progress.max(heartbeat).max(accepted)`，180s 全空就判「执行端失联」
/// 并把卡按回排队。TUI 只手攥着 job 却没进度时（本地队列排着、模型还没出首字、
/// 长命 AIDE 等待），一条 progress 都没有，于是被误杀——所以本地还攥着的 job
/// 每 30s 补一次心跳，排队就老老实实排队，不再被当失联。
pub(super) fn held_job_ids(
    inflight: &Option<Inflight>,
    side: &Option<Inflight>,
    backgrounds: &HashMap<String, Inflight>,
    queue: &VecDeque<JobReq>,
    voices: &HashMap<String, (u64, JobReq, watch::Sender<bool>)>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut keep = |id: &str, ids: &mut Vec<String>| {
        if !id.is_empty() && seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    };
    for job in queue {
        keep(&job.job_id, &mut ids);
    }
    if let Some(running) = inflight {
        keep(&running.job.job_id, &mut ids);
    }
    if let Some(running) = side {
        keep(&running.job.job_id, &mut ids);
    }
    for (id, running) in backgrounds {
        keep(id, &mut ids);
        keep(&running.job.job_id, &mut ids);
    }
    for (_, job, _) in voices.values() {
        keep(&job.job_id, &mut ids);
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str) -> JobReq {
        JobReq {
            job_id: id.into(),
            runner: String::new(),
            scope: Scope::Room,
            asker: String::new(),
            to: None,
            text: String::new(),
            mcp_config: None,
            images: vec![],
            transcript: vec![],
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

    fn inflight(id: &str) -> Inflight {
        let (cancel, _) = watch::channel(false);
        Inflight {
            cancel,
            job: job(id),
            gen: 0,
            log: Arc::new(Mutex::new(RunLog::default())),
        }
    }

    /// 本地排队的 job 也必须上报心跳，否则 hub 180s 后按「执行端失联」杀回排队。
    #[test]
    fn held_job_ids_covers_queue_and_runners() {
        let mut queue: VecDeque<JobReq> = VecDeque::new();
        queue.push_back(job("queued-1"));
        queue.push_back(job("queued-1"));
        let mut backgrounds: HashMap<String, Inflight> = HashMap::new();
        backgrounds.insert("bg-1".into(), inflight("bg-1"));
        let mut voices: HashMap<String, (u64, JobReq, watch::Sender<bool>)> = HashMap::new();
        let (cancel, _) = watch::channel(false);
        voices.insert("v-1".into(), (1, job("v-1"), cancel));

        let ids = held_job_ids(
            &Some(inflight("fg-1")),
            &Some(inflight("side-1")),
            &backgrounds,
            &queue,
            &voices,
        );

        for want in ["queued-1", "fg-1", "side-1", "bg-1", "v-1"] {
            assert_eq!(
                ids.iter().filter(|id| id.as_str() == want).count(),
                1,
                "{want} 必须恰好上报一次：{ids:?}"
            );
        }
        assert_eq!(ids.len(), 5, "不应重复：{ids:?}");
    }

    #[test]
    fn held_job_ids_empty_when_idle() {
        let ids = held_job_ids(
            &None,
            &None,
            &HashMap::new(),
            &VecDeque::new(),
            &HashMap::new(),
        );
        assert!(ids.is_empty());
    }
}
