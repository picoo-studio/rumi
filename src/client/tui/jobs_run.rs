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

pub(super) fn pump_backgrounds(
    inflight: &Option<Inflight>,
    backgrounds: &mut HashMap<String, Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    loc: CopilotLoc<'_>,
    job_gen: &mut u64,
) {
    let Some(net) = net.cloned() else {
        return;
    };
    while background_count(inflight, backgrounds) < crate::protocol::BACKGROUND_SLOTS {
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
            run_plain(job, net, bin, cwd, allow_tools, cancel_rx, None, None).await;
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
    context: Option<String>,
    allow_tools: bool,
    gen: u64,
) -> watch::Sender<bool> {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let voice = voice_job_key(&job);
    tokio::spawn(async move {
        run_plain(job, net, bin, cwd, allow_tools, cancel_rx, context, None).await;
        let _ = notes.send(Note::VoiceIdle(voice, gen));
    });
    cancel
}

pub(super) fn voice_job_key(job: &JobReq) -> String {
    job.job_id.clone()
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[tokio::test]
    async fn background_queue_runs_three_jobs_for_one_runner_beside_foreground() {
        let (cancel, _) = watch::channel(false);
        let mut foreground = job("foreground");
        foreground.foreground = true;
        let inflight = Some(Inflight {
            cancel,
            job: foreground.clone(),
            gen: 0,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut backgrounds = HashMap::new();
        let mut queue = VecDeque::from([
            foreground,
            job("first"),
            job("second"),
            job("third"),
            job("fourth"),
        ]);
        let (net, _messages) = mpsc::channel(32);
        let (notes, _updates) = mpsc::unbounded_channel();
        let mut gen = 0;
        let pump = |backgrounds: &mut HashMap<String, Inflight>,
                    queue: &mut VecDeque<JobReq>,
                    gen: &mut u64| {
            pump_backgrounds(
                &inflight,
                backgrounds,
                queue,
                Some(&net),
                &notes,
                CopilotLoc {
                    bin: std::path::Path::new("unused-test-backend"),
                    cwd: std::path::Path::new("."),
                },
                gen,
            );
        };
        pump(&mut backgrounds, &mut queue, &mut gen);
        assert_eq!(background_count(&inflight, &backgrounds), 3);
        assert_eq!(gen, 3);
        for id in ["first", "second", "third"] {
            assert_eq!(backgrounds[id].job.runner, "worker");
        }
        assert_eq!(
            queue
                .iter()
                .map(|job| job.job_id.as_str())
                .collect::<Vec<_>>(),
            ["foreground", "fourth"]
        );
        let finished = backgrounds.remove("second").unwrap();
        finished.cancel.send(true).unwrap();
        pump(&mut backgrounds, &mut queue, &mut gen);
        assert_eq!(background_count(&inflight, &backgrounds), 3);
        assert_eq!(backgrounds["first"].gen, 1);
        assert_eq!(backgrounds["third"].gen, 3);
        assert_eq!(backgrounds["fourth"].gen, 4);
        assert_eq!(queue.len(), 1);
        assert!(queue[0].foreground);
        for running in backgrounds.values() {
            running.cancel.send(true).unwrap();
        }
    }
}
