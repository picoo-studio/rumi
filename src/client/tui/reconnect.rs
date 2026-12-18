//! reconnect responsibility extracted from the event loop.

use super::*;
use crate::client::device::HubCandidate;
use crate::client::handshake::JoinFail;

pub(super) type Conn = (
    tokio::net::tcp::OwnedReadHalf,
    tokio::net::tcp::OwnedWriteHalf,
    ServerMsg,
);

pub(super) fn spawn_boot(
    tx: mpsc::UnboundedSender<Note>,
    candidates: Vec<HubCandidate>,
    name: String,
    session: String,
    data: std::path::PathBuf,
    editor: bool,
) {
    tokio::spawn(async move {
        let result = dial_chain(&candidates, name, session, &data, editor).await;
        let _ = tx.send(Note::Boot(result));
    });
}

/// 连上超过 RECONNECT_STABLE 才把失败次数清零。短连接接着涨，避免刚重连又被踢时每 200ms 再来。
pub(super) fn reset_fail_streak(up_for: Option<Duration>) -> bool {
    up_for.is_some_and(|d| d >= RECONNECT_STABLE)
}

pub(super) fn backoff_ms(fails: u32) -> u64 {
    let shift = fails.saturating_sub(1).min(5);
    200u64.saturating_mul(1u64 << shift)
}

/// 第 fails 次失败后的提示；None 就是现有的「不再重连」终止点（候选链全不通也照此收口）。
pub(super) fn reconnect_toast(fails: u32, why: &str) -> Option<String> {
    (fails <= RECONNECT_MAX).then(|| format!("{why} · 重连中"))
}

pub(super) fn gave_up_toast(why: &str) -> String {
    format!("{why} · 不再重连")
}

pub(super) fn schedule_reconnect(
    ui: &mut UiState,
    fails: &mut u32,
    gen: &Arc<AtomicU64>,
    notes: &mpsc::UnboundedSender<Note>,
    opts: &ClientOpts,
    candidates: &[HubCandidate],
    why: &str,
) {
    *fails += 1;
    let Some(toast) = reconnect_toast(*fails, why) else {
        super::commands::restore_pending_sends(ui);
        ui.toast = gave_up_toast(why);
        return;
    };
    ui.toast = toast;
    let wait = Duration::from_millis(backoff_ms(*fails));
    let mine = gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen = gen.clone();
    let notes = notes.clone();
    let candidates = candidates.to_vec();
    let data = opts.data.clone();
    let editor = opts.edit;
    let who = if ui.name.is_empty() {
        ui.login.clone()
    } else {
        ui.name.clone()
    };
    ui.login = who.clone();
    let session = ui.session.clone();
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let result = dial_chain(&candidates, who, session, &data, editor).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let _ = notes.send(Note::Boot(result));
    });
}

/// 一轮：按链序试，只对「连不上 / 握手超时」推进到下一个候选；
/// hub 明确拒绝（口令不对等）立即终止本轮，避免把配置错误掩盖成"降级成功"。
/// 每轮都从链首开始，所以主 hub 恢复后下一轮自然回到主 hub。
pub(super) async fn dial_chain(
    candidates: &[HubCandidate],
    name: String,
    session: String,
    data: &std::path::Path,
    editor: bool,
) -> Result<(Conn, usize), String> {
    let mut failures: Vec<(String, String)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        match dial(candidate, name.clone(), session.clone(), data, editor).await {
            Ok(conn) => {
                if index > 0 {
                    crate::log_err(
                        data,
                        &format!("主 hub 不可达，已切到候选 {}", candidate.label()),
                    );
                }
                return Ok((conn, index));
            }
            Err(fail) => {
                let transient = fail.is_transient();
                let reason = fail.message();
                if !transient {
                    crate::log_err(
                        data,
                        &format!("候选 {} 拒绝登录: {reason}", candidate.label()),
                    );
                    return Err(reason);
                }
                failures.push((candidate.label(), reason));
            }
        }
    }
    Err(chain_error(candidates, failures))
}

/// 单地址保持原来的错误文案（老配置文件行为不变）；多候选才把每一跳的原因串起来。
fn chain_error(candidates: &[HubCandidate], mut failures: Vec<(String, String)>) -> String {
    if candidates.len() <= 1 {
        return failures
            .pop()
            .map(|(_, reason)| reason)
            .unwrap_or_else(|| "没有可用的 hub 候选".into());
    }
    let lines: Vec<String> = failures
        .into_iter()
        .map(|(label, reason)| format!("{label} {reason}"))
        .collect();
    format!("全部候选不通（{} 个）：{}", lines.len(), lines.join("；"))
}

pub(super) async fn dial(
    candidate: &HubCandidate,
    name: String,
    session: String,
    data: &std::path::Path,
    editor: bool,
) -> Result<Conn, JoinFail> {
    let host = candidate.host.as_str();
    let port = candidate.port;
    ensure_hub(host, port, &candidate.token, data)
        .await
        .map_err(JoinFail::Transient)?;
    let sock = TcpStream::connect((host, port))
        .await
        .map_err(|e| JoinFail::Transient(e.to_string()))?;
    rumi_core::tcp::tune_socket(&sock);
    let (mut r, mut w) = sock.into_split();
    let welcome = crate::client::handshake::join_reply(
        &mut r,
        &mut w,
        &ClientMsg::Join {
            name,
            token: candidate.token.clone(),
            agent: true,
            editor,
            silent: false,
            device: crate::client::device::stable_device(data),
            client_kind: ClientKind::Desktop,
            session,
        },
    )
    .await?;
    crate::client::device::prepare_mcp_config(data).map_err(JoinFail::Transient)?;
    crate::client::handshake::write_msg_with_timeout(
        &mut w,
        &ClientMsg::Executors {
            list: crate::executor::cards(data),
            mcp_servers: crate::agent::rig_rmcp::local_server_names(data),
        },
    )
    .await
    .map_err(|e| JoinFail::Transient(e.to_string()))?;
    Ok((r, w, welcome))
}

pub(super) async fn net_loop(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    mut rx: mpsc::Receiver<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
) {
    let why = 'connection: loop {
        // read_exact is not cancellation-safe: keep this future across outgoing messages.
        let incoming = read_msg::<ServerMsg>(&mut read);
        tokio::pin!(incoming);
        loop {
            tokio::select! {
                biased;
                msg = rx.recv() => {
                    match msg {
                        Some(msg) => {
                            if let Err(e) = write_msg(&mut write, &msg).await {
                                break 'connection format!("写出失败 ({e})");
                            }
                        }
                        None => return,
                    }
                }
                result = &mut incoming => {
                    match result {
                        Ok(ServerMsg::DevicePing { id }) => {
                            if let Err(e) = write_msg(&mut write, &ClientMsg::DevicePong { id }).await {
                                break 'connection format!("设备回执写出失败 ({e})");
                            }
                            continue 'connection;
                        }
                        Ok(msg) => {
                            if notes.send(Note::Srv(msg)).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            if skippable_frame(&e) {
                                crate::log_err_here(&format!("坏帧，丢掉: {e}"));
                                continue 'connection;
                            }
                            break 'connection read_why(&e);
                        }
                    }
                    continue 'connection;
                }
            }
        }
    };
    let _ = notes.send(Note::Down(why));
}

pub(super) fn read_why(e: &std::io::Error) -> String {
    let kind = match e.kind() {
        std::io::ErrorKind::UnexpectedEof => "hub 关掉了连接",
        std::io::ErrorKind::ConnectionReset => "连接被重置",
        std::io::ErrorKind::ConnectionAborted => "连接被中止",
        std::io::ErrorKind::TimedOut => "读超时",
        std::io::ErrorKind::InvalidData => "帧坏了",
        _ => "读失败",
    };
    format!("{kind} ({e})")
}

/// 连接建立时的本机 hub 身份：hub.json 的 pid + runtime 登记的 started_at。
/// 连远端 hub 或读不到本地登记时为 None，断线时不猜测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HubIdentity {
    pub(super) pid: u32,
    pub(super) started_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DownCause {
    /// pid 或 started_at 变了：hub 例行重启，不是故障。
    Restarted { old_pid: u32, new_pid: u32 },
    /// 本机没有 hub 进程登记；重连时 ensure_hub 会拉起。
    NotRunning,
    /// 同一 pid、started_at 未变：真断链。
    SameHub,
    /// 远端 hub 或身份缺失：不猜测。
    Unknown,
}

/// 只有回环地址且端口与 hub.json 启动配置一致，才认本地身份。
fn local_hub_meta(data: &std::path::Path, candidate: &HubCandidate) -> Option<crate::cli::HubMeta> {
    if !crate::client::device::is_loopback_host(&candidate.host) {
        return None;
    }
    let meta = crate::cli::read_hub_meta(data)?;
    if meta
        .launch
        .as_ref()
        .is_some_and(|launch| launch.port != candidate.port)
    {
        return None;
    }
    Some(meta)
}

/// 复用 device_state 的 ProcessState 解析与 process_start：
/// 崩溃残留、pid 复用（进程实际启动时间对不上登记）不算同一个 hub。
fn hub_identity_of(data: &std::path::Path, meta: &crate::cli::HubMeta) -> Option<HubIdentity> {
    let path = data.join("runtime").join(format!("{}.json", meta.pid));
    let bytes = std::fs::read(path).ok()?;
    let record: rumi_core::protocol::ProcessState = serde_json::from_slice(&bytes).ok()?;
    if record.pid != meta.pid || record.role != "hub" {
        return None;
    }
    let start = crate::device_state::process_start(meta.pid).ok()?;
    (start == record.started_at).then(|| HubIdentity {
        pid: meta.pid,
        started_at: record.started_at,
    })
}

/// 连上时记一份本机 hub 身份；Down 时重读对比。
pub(super) fn snapshot_hub_identity(
    data: &std::path::Path,
    candidate: Option<&HubCandidate>,
) -> Option<HubIdentity> {
    hub_identity_of(data, &local_hub_meta(data, candidate?)?)
}

pub(super) fn classify_down(
    data: &std::path::Path,
    candidate: Option<&HubCandidate>,
    was: Option<&HubIdentity>,
) -> DownCause {
    let Some(candidate) = candidate.filter(|c| crate::client::device::is_loopback_host(&c.host))
    else {
        return DownCause::Unknown;
    };
    let Some(meta) = crate::cli::read_hub_meta(data) else {
        return DownCause::NotRunning;
    };
    if meta
        .launch
        .as_ref()
        .is_some_and(|launch| launch.port != candidate.port)
    {
        return DownCause::Unknown;
    }
    match (was, hub_identity_of(data, &meta)) {
        (_, None) => DownCause::NotRunning,
        (None, Some(_)) => DownCause::Unknown,
        (Some(old), Some(now)) if old != &now => DownCause::Restarted {
            old_pid: old.pid,
            new_pid: now.pid,
        },
        (Some(_), Some(_)) => DownCause::SameHub,
    }
}

/// 断链文案：只有真断链保留原「连接断了: {why}」，其余不报故障。
pub(super) fn down_line(cause: &DownCause, why: &str) -> String {
    match cause {
        DownCause::Restarted { old_pid, new_pid } => {
            format!("hub 重启（pid {old_pid} → {new_pid}）")
        }
        DownCause::NotRunning => "本机 hub 未在运行，正在拉起".into(),
        DownCause::SameHub => format!("连接断了: {why}"),
        DownCause::Unknown => format!("连接断了（hub 身份未知）: {why}"),
    }
}

/// 在途气泡：真断链保持 Phase::Error；重启／未运行／未知按中断处理，
/// 标 Done 并注明中断，任务重派由 suspend 负责。
pub(super) fn mark_inflight_down(bubbles: &mut [Bubble], cause: &DownCause, line: &str) {
    let interrupted = !matches!(cause, DownCause::SameHub);
    for b in bubbles {
        if !matches!(b.phase, Phase::Thinking | Phase::Streaming) {
            continue;
        }
        b.phase = if interrupted { Phase::Done } else { Phase::Error };
        if b.text.is_empty() {
            b.text = line.to_string();
        } else if interrupted {
            b.text.push_str("\n（连接中断）");
        }
        b.status.clear();
    }
}

/// 与「断了」配对的恢复提示：hub 重启写明断线用时，其余说明连接已恢复。
pub(super) fn recovery_note(cause: Option<DownCause>, down_for: Option<Duration>) -> Option<String> {
    let elapsed = down_for.map(|d| format!("{:.1}s", d.as_secs_f64()));
    Some(match cause? {
        DownCause::Restarted { new_pid, .. } => match elapsed {
            Some(t) => format!("已重连 · hub 重启恢复（pid {new_pid}），断线用时 {t}"),
            None => format!("已重连 · hub 重启恢复（pid {new_pid}）"),
        },
        DownCause::NotRunning => "已重连 · 本机 hub 已拉起".into(),
        DownCause::SameHub => "已重连 · 连接已恢复".into(),
        DownCause::Unknown => "已重连 · 连接已恢复（hub 身份未知）".into(),
    })
}

pub(super) fn sys_bubble(text: String) -> Bubble {
    Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text,
        details: None,
        status: String::new(),
        phase: Phase::Done,
        ts: rumi_core::protocol::now_ms(),
        tag: String::new(),
        task_id: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rumi-tui-reconnect-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    fn local_candidate() -> HubCandidate {
        HubCandidate {
            host: "127.0.0.1".into(),
            port: 18999,
            token: String::new(),
        }
    }

    /// 写 hub.json + runtime 登记；started_at 与真实进程一致时才算活着的 hub。
    fn write_hub(data: &std::path::Path, pid: u32, started_at: &str) -> HubIdentity {
        let meta = serde_json::json!({
            "pid": pid, "exe": "fixture", "build": "fixture",
            "launch": {"host": "127.0.0.1", "port": 18999, "http_port": 0}
        });
        std::fs::write(data.join("hub.json"), meta.to_string()).unwrap();
        let process = rumi_core::protocol::ProcessState {
            role: "hub".into(),
            pid,
            version: "rumi test".into(),
            sha: "fixture".into(),
            started_at: started_at.into(),
            started_at_ms: 1,
        };
        let runtime = data.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(
            runtime.join(format!("{pid}.json")),
            serde_json::to_vec(&process).unwrap(),
        )
        .unwrap();
        HubIdentity {
            pid,
            started_at: started_at.into(),
        }
    }

    #[test]
    fn classify_distinguishes_restart_from_real_break() {
        let data = temp_dir("classify");
        let pid = std::process::id();
        let start = crate::device_state::process_start(pid).unwrap();
        let id = write_hub(&data, pid, &start);
        let cand = local_candidate();
        assert_eq!(
            classify_down(&data, Some(&cand), Some(&id)),
            DownCause::SameHub
        );
        let old = HubIdentity {
            pid: pid + 1,
            started_at: start.clone(),
        };
        assert_eq!(
            classify_down(&data, Some(&cand), Some(&old)),
            DownCause::Restarted {
                old_pid: pid + 1,
                new_pid: pid
            }
        );
        // pid 复用但 started_at 变了，同样算重启。
        let reused = HubIdentity {
            pid,
            started_at: "old process".into(),
        };
        assert_eq!(
            classify_down(&data, Some(&cand), Some(&reused)),
            DownCause::Restarted {
                old_pid: pid,
                new_pid: pid
            }
        );
        // 连上时没记到身份：不猜测。
        assert_eq!(classify_down(&data, Some(&cand), None), DownCause::Unknown);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn classify_remote_unknown_and_stopped_hub_not_running() {
        let data = temp_dir("remote");
        let pid = std::process::id();
        let start = crate::device_state::process_start(pid).unwrap();
        let id = write_hub(&data, pid, &start);
        let remote = HubCandidate {
            host: "hub.example".into(),
            port: 18999,
            token: String::new(),
        };
        assert_eq!(
            classify_down(&data, Some(&remote), Some(&id)),
            DownCause::Unknown
        );
        assert_eq!(classify_down(&data, None, Some(&id)), DownCause::Unknown);
        // 端口与 hub.json 启动配置不符：不猜测。
        let other_port = HubCandidate {
            host: "127.0.0.1".into(),
            port: 19000,
            token: String::new(),
        };
        assert_eq!(
            classify_down(&data, Some(&other_port), Some(&id)),
            DownCause::Unknown
        );
        // hub.json 没了 → 本机 hub 未在运行。
        std::fs::remove_file(data.join("hub.json")).unwrap();
        assert_eq!(
            classify_down(&data, Some(&local_candidate()), Some(&id)),
            DownCause::NotRunning
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn stale_registration_is_not_running() {
        let data = temp_dir("stale");
        let pid = std::process::id();
        let id = write_hub(&data, pid, "old process");
        assert_eq!(
            classify_down(&data, Some(&local_candidate()), Some(&id)),
            DownCause::NotRunning
        );
        assert!(snapshot_hub_identity(&data, Some(&local_candidate())).is_none());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn snapshot_matches_live_registration() {
        let data = temp_dir("snapshot");
        let pid = std::process::id();
        let start = crate::device_state::process_start(pid).unwrap();
        let id = write_hub(&data, pid, &start);
        assert_eq!(
            snapshot_hub_identity(&data, Some(&local_candidate())),
            Some(id)
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    fn bubble(phase: Phase, text: &str) -> Bubble {
        Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Llm,
            from: "rumi".into(),
            text: text.into(),
            details: None,
            status: "跑着".into(),
            phase,
            ts: 0,
            tag: String::new(),
            task_id: String::new(),
        }
    }

    #[test]
    fn restart_marks_inflight_interrupted_not_error() {
        let cause = DownCause::Restarted {
            old_pid: 1,
            new_pid: 2,
        };
        let line = down_line(&cause, "eof");
        let mut bubbles = vec![
            bubble(Phase::Streaming, "半句"),
            bubble(Phase::Thinking, ""),
            bubble(Phase::Done, "已完成"),
        ];
        mark_inflight_down(&mut bubbles, &cause, &line);
        assert_eq!(bubbles[0].phase, Phase::Done);
        assert!(bubbles[0].text.ends_with("（连接中断）"));
        assert_eq!(bubbles[1].phase, Phase::Done);
        assert_eq!(bubbles[1].text, line);
        assert_eq!(bubbles[2].text, "已完成");
        assert_eq!(bubbles[2].status, "跑着");

        // 真断链保留原来的 Error 语义。
        let mut real = vec![bubble(Phase::Streaming, "")];
        mark_inflight_down(&mut real, &DownCause::SameHub, "连接断了: x");
        assert_eq!(real[0].phase, Phase::Error);
        assert_eq!(real[0].text, "连接断了: x");
    }

    #[test]
    fn down_lines_and_recovery_pair() {
        assert_eq!(
            down_line(
                &DownCause::Restarted {
                    old_pid: 1,
                    new_pid: 2
                },
                "eof"
            ),
            "hub 重启（pid 1 → 2）"
        );
        assert_eq!(
            down_line(&DownCause::NotRunning, "eof"),
            "本机 hub 未在运行，正在拉起"
        );
        assert_eq!(down_line(&DownCause::SameHub, "eof"), "连接断了: eof");
        assert_eq!(
            down_line(&DownCause::Unknown, "eof"),
            "连接断了（hub 身份未知）: eof"
        );
        assert_eq!(
            recovery_note(
                Some(DownCause::Restarted {
                    old_pid: 1,
                    new_pid: 2
                }),
                Some(Duration::from_millis(1500))
            )
            .unwrap(),
            "已重连 · hub 重启恢复（pid 2），断线用时 1.5s"
        );
        assert_eq!(
            recovery_note(Some(DownCause::NotRunning), None).unwrap(),
            "已重连 · 本机 hub 已拉起"
        );
        assert_eq!(
            recovery_note(Some(DownCause::Unknown), None).unwrap(),
            "已重连 · 连接已恢复（hub 身份未知）"
        );
        assert!(recovery_note(None, None).is_none());
    }
}
