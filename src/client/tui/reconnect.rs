//! reconnect responsibility extracted from the event loop.

use super::*;
use crate::client::device::HubCandidate;
use crate::client::handshake::JoinFail;

pub(super) type Conn = (
    tokio::net::tcp::OwnedReadHalf,
    tokio::net::tcp::OwnedWriteHalf,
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
) -> Result<Conn, String> {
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
                return Ok(conn);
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
    crate::client::handshake::send_join_and_confirm(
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
    let config = crate::client::device::prepare_mcp_config(data).map_err(JoinFail::Transient)?;
    crate::client::handshake::write_msg_with_timeout(&mut w, &ClientMsg::McpConfig { config })
        .await
        .map_err(|e| JoinFail::Transient(e.to_string()))?;
    Ok((r, w))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(host: &str, port: u16, token: &str) -> HubCandidate {
        HubCandidate {
            host: host.into(),
            port,
            token: token.into(),
        }
    }

    /// 有远端 host 时客户端不自动拉起本机 hub，测试里才不会真去 spawn serve。
    fn client_data() -> std::path::PathBuf {
        let data = crate::test_util::scratch();
        std::fs::write(
            data.join("prefer-hub.json"),
            r#"{"host": "hub.example", "port": 9000}"#,
        )
        .expect("seed prefer-hub.json");
        data
    }

    /// 拿一个当前没人监听的端口，模拟「主 hub 连不上」。
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind free port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        port
    }

    #[tokio::test]
    async fn main_unreachable_switches_to_second_candidate() {
        let data = client_data();
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .expect("start hub");
        let candidates = vec![
            candidate("127.0.0.1", closed_port(), ""),
            candidate("127.0.0.1", hub.addr.port(), ""),
        ];

        let conn = dial_chain(&candidates, "mac".into(), String::new(), &data, false)
            .await
            .expect("主地址不可达时应切到第二个候选");
        drop(conn);
        let log = std::fs::read_to_string(data.join("error.log")).unwrap_or_default();
        assert!(log.contains("已切到候选 127.0.0.1"), "{log}");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn handshake_failure_also_advances_to_next_candidate() {
        let data = client_data();
        // 端口通但握手就断：只有「连不上 / 握手超时」才该往后走。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let silent_port = listener.local_addr().expect("addr").port();
        let dropper = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                drop(sock);
            }
        });
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .expect("start hub");
        let candidates = vec![
            candidate("127.0.0.1", silent_port, ""),
            candidate("127.0.0.1", hub.addr.port(), ""),
        ];

        let conn = dial_chain(&candidates, "mac".into(), String::new(), &data, false)
            .await
            .expect("握手失败也应换下一个候选");
        drop(conn);
        dropper.abort();
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn refused_login_stops_the_round_instead_of_falling_back() {
        let data = client_data();
        let hub = crate::hub::start_hub(
            "127.0.0.1",
            0,
            "right-token".to_string(),
            crate::test_util::scratch(),
        )
        .await
        .expect("start hub");
        let candidates = vec![
            candidate("127.0.0.1", hub.addr.port(), "wrong-token"),
            candidate("127.0.0.1", closed_port(), ""),
        ];

        let error = dial_chain(&candidates, "mac".into(), String::new(), &data, false)
            .await
            .expect_err("口令被拒不该静默降级");
        assert_eq!(error, "token 不对");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn all_candidates_failing_still_gives_up_after_six_tries() {
        let data = client_data();
        let candidates = vec![
            candidate("127.0.0.1", closed_port(), ""),
            candidate("127.0.0.1", closed_port(), ""),
        ];
        let error = dial_chain(&candidates, "mac".into(), String::new(), &data, false)
            .await
            .expect_err("两跳都不通");
        assert!(error.starts_with("全部候选不通（2 个）"), "{error}");

        let mut fails = 0u32;
        for _ in 0..RECONNECT_MAX {
            fails += 1;
            assert!(
                reconnect_toast(fails, &error).is_some(),
                "第 {fails} 次仍要重连"
            );
        }
        fails += 1;
        assert!(reconnect_toast(fails, &error).is_none(), "第 7 次收口");
        assert_eq!(gave_up_toast(&error), format!("{error} · 不再重连"));
    }

    #[tokio::test]
    async fn single_candidate_keeps_plain_error_text() {
        let data = client_data();
        let candidates = vec![candidate("127.0.0.1", closed_port(), "")];
        let error = dial_chain(&candidates, "mac".into(), String::new(), &data, false)
            .await
            .expect_err("单地址不通");
        assert!(!error.contains("候选"), "单地址不该套候选链文案：{error}");
        assert!(
            error.contains("hub 不在"),
            "单地址仍走原来的错误出口：{error}"
        );
    }
}
