//! reconnect responsibility extracted from the event loop.

use super::*;

pub(super) fn spawn_boot(
    tx: mpsc::UnboundedSender<Note>,
    host: String,
    port: u16,
    token: String,
    name: String,
    session: String,
    data: std::path::PathBuf,
    editor: bool,
) {
    tokio::spawn(async move {
        let result = dial(&host, port, &token, name, session, &data, editor).await;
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

pub(super) fn schedule_reconnect(
    ui: &mut UiState,
    fails: &mut u32,
    gen: &Arc<AtomicU64>,
    notes: &mpsc::UnboundedSender<Note>,
    opts: &ClientOpts,
    why: &str,
) {
    *fails += 1;
    if *fails > RECONNECT_MAX {
        ui.toast = format!("{why} · 不再重连");
        return;
    }
    ui.toast = format!("{why} · 重连中");
    let wait = Duration::from_millis(backoff_ms(*fails));
    let mine = gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen = gen.clone();
    let notes = notes.clone();
    let host = opts.host.clone();
    let port = opts.port;
    let token = opts.token.clone();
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
        let result = dial(&host, port, &token, who, session, &data, editor).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let _ = notes.send(Note::Boot(result));
    });
}

pub(super) async fn dial(
    host: &str,
    port: u16,
    token: &str,
    name: String,
    session: String,
    data: &std::path::Path,
    editor: bool,
) -> Result<
    (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ),
    String,
> {
    ensure_hub(host, port, token, data).await?;
    let sock = TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    crate::wire::tune_socket(&sock);
    let (r, mut w) = sock.into_split();
    write_msg(
        &mut w,
        &ClientMsg::Join {
            name,
            token: token.to_string(),
            agent: true,
            editor,
            silent: false,
            device: crate::client::device::stable_device(data),
            client_kind: ClientKind::Desktop,
            session,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let config = crate::client::device::prepare_mcp_config(data)?;
    write_msg(&mut w, &ClientMsg::McpConfig { config })
        .await
        .map_err(|e| e.to_string())?;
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
mod boundary_tests {
    use super::*;
    use std::{future::Future, task::Poll};
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn two_tuis_same_device_survive_keepalive_windows() {
        let data = crate::test_util::scratch();
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut connections = Vec::new();
        for _ in 0..2 {
            let (notes, mut events) = mpsc::unbounded_channel();
            spawn_boot(
                notes,
                "127.0.0.1".into(),
                hub.addr.port(),
                String::new(),
                "fiction-tui-owner".into(),
                tests::sample().session,
                data.clone(),
                false,
            );
            let Note::Boot(Ok((mut read, write))) =
                tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .expect("TUI boot timed out")
                    .expect("TUI boot channel closed")
            else {
                panic!("TUI boot failed");
            };
            assert!(matches!(
                read_msg::<ServerMsg>(&mut read).await.unwrap(),
                ServerMsg::Ok { .. }
            ));
            connections.push((read, write));
        }
        let mut tasks = Vec::new();
        for (mut read, mut write) in connections {
            tasks.push(tokio::spawn(async move {
                for _ in 0..2 {
                    tokio::time::timeout(Duration::from_secs(15), async {
                        loop {
                            let msg = read_msg::<ServerMsg>(&mut read)
                                .await
                                .expect("TUI disconnected before keepalive (early eof)");
                            if let ServerMsg::DevicePing { id } = msg {
                                write_msg(&mut write, &ClientMsg::DevicePong { id })
                                    .await
                                    .unwrap();
                                break;
                            }
                        }
                    })
                    .await
                    .expect("TUI did not receive keepalive");
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn device_tools_network_answers_probes_without_chat_or_model() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (read, write) = client.unwrap().into_split();
        let (mut server_read, mut server_write) = accepted.unwrap().0.into_split();
        let (_tx, rx) = mpsc::channel(2);
        let (notes, mut events) = mpsc::unbounded_channel();
        let network = tokio::spawn(net_loop(read, write, rx, notes));
        write_msg(
            &mut server_write,
            &ServerMsg::DevicePing { id: "nonce".into() },
        )
        .await
        .unwrap();
        let ack: ClientMsg =
            tokio::time::timeout(Duration::from_secs(2), read_msg(&mut server_read))
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(ack, ClientMsg::DevicePong { id } if id == "nonce"));
        write_msg(
            &mut server_write,
            &ServerMsg::Sys {
                text: "aligned".into(),
                ts: 1,
            },
        )
        .await
        .unwrap();
        assert!(matches!(events.recv().await.unwrap(),
            Note::Srv(ServerMsg::Sys { text, .. }) if text == "aligned"));
        server_write.shutdown().await.unwrap();
        network.await.unwrap();
    }

    #[tokio::test]
    async fn outgoing_messages_preserve_partial_incoming_frames() {
        let frame = crate::wire::frame_of(&ServerMsg::Sys {
            text: "fragmented 中文".into(),
            ts: 1700000000000,
        })
        .unwrap();
        let body_cut = frame.windows(4).position(|w| w == b"\":17").unwrap();
        assert_eq!(
            u32::from_le_bytes(frame[body_cut..body_cut + 4].try_into().unwrap()),
            925973026
        );
        for cut in [body_cut, 1, 2, 3, 4, frame.len() - 1] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (client, accepted) = tokio::join!(
                TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept()
            );
            let (read, write) = client.unwrap().into_split();
            let (mut server_read, mut server_write) = accepted.unwrap().0.into_split();
            server_write.write_all(&frame[..cut]).await.unwrap();
            read.readable().await.unwrap();
            let (tx, rx) = mpsc::channel(2);
            let (notes, mut events) = mpsc::unbounded_channel();
            let network = net_loop(read, write, rx, notes);
            tokio::pin!(network);
            std::future::poll_fn(|cx| {
                assert!(network.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            tx.send(ClientMsg::Say {
                text: "while receiving".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await
            .unwrap();
            let server = async {
                assert!(matches!(
                    read_msg::<ClientMsg>(&mut server_read).await.unwrap(),
                    ClientMsg::Say { .. }
                ));
                server_write.write_all(&frame[cut..]).await.unwrap();
                let junk = crate::wire::frame_of(&serde_json::json!({"t": "unknown"})).unwrap();
                server_write.write_all(&junk).await.unwrap();
                write_msg(
                    &mut server_write,
                    &ServerMsg::Sys {
                        text: "still aligned".into(),
                        ts: 2,
                    },
                )
                .await
                .unwrap();
                server_write.shutdown().await.unwrap();
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(&mut network, server);
            })
            .await
            .expect("fragmented exchange timed out");
            assert!(
                matches!(
                    events.try_recv().unwrap(),
                    Note::Srv(ServerMsg::Sys { text, ts: 1700000000000 })
                        if text == "fragmented 中文"
                ),
                "lost partial frame at byte {cut}"
            );
            assert!(matches!(
                events.try_recv().unwrap(),
                Note::Srv(ServerMsg::Sys { text, ts: 2 }) if text == "still aligned"
            ));
            assert!(matches!(events.try_recv().unwrap(), Note::Down(_)));
        }
    }

    #[test]
    fn drop_keeps_the_io_reason() {
        let eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "unexpected eof");
        assert!(read_why(&eof).starts_with("hub 关掉了连接"));
        let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(read_why(&reset).contains("连接被重置"));
    }

    #[test]
    fn short_session_keeps_the_fail_streak() {
        assert!(!reset_fail_streak(None));
        assert!(!reset_fail_streak(Some(Duration::from_secs(1))));
        assert!(reset_fail_streak(Some(RECONNECT_STABLE)));
    }

    #[test]
    fn reconnect_waits_grow_then_cap() {
        assert_eq!(backoff_ms(1), 200);
        assert_eq!(backoff_ms(2), 400);
        assert_eq!(backoff_ms(3), 800);
        assert_eq!(backoff_ms(6), 6400);
        assert_eq!(backoff_ms(12), 6400);
    }
}
