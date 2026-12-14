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
            aide_execution: true,
        },
    )
    .await?;
    let config = crate::client::device::prepare_mcp_config(data).map_err(JoinFail::Transient)?;
    crate::client::handshake::write_msg_with_timeout(&mut w, &ClientMsg::McpConfig { config })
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
