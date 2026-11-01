//! reconnect responsibility extracted from the event loop.

use super::*;

pub(super) fn spawn_boot(
    tx: mpsc::UnboundedSender<Note>,
    host: String,
    port: u16,
    token: String,
    name: String,
    data: std::path::PathBuf,
    editor: bool,
) {
    tokio::spawn(async move {
        let result = dial(&host, port, &token, name, &data, editor).await;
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
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let result = dial(&host, port, &token, who, &data, editor).await;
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
    let _ = sock.set_nodelay(true);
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
            session: String::new(),
        },
    )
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
    let why = loop {
        tokio::select! {
            biased;
            msg = rx.recv() => {
                match msg {
                    Some(msg) => {
                        if let Err(e) = write_msg(&mut write, &msg).await {
                            break format!("写出失败 ({e})");
                        }
                    }
                    None => return,
                }
            }
            incoming = read_msg::<ServerMsg>(&mut read) => {
                match incoming {
                    Ok(msg) => {
                        if notes.send(Note::Srv(msg)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        if skippable_frame(&e) {
                            crate::log_err_here(&format!("坏帧，丢掉: {e}"));
                            continue;
                        }
                        break read_why(&e);
                    }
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
