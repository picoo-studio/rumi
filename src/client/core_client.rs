#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rumi_core::client::{Client, Join};
    use rumi_core::protocol::{ClientMsg, Phase, Scope, ServerMsg};

    use crate::hub::start_hub;

    use crate::test_util::scratch;

    async fn until<F>(client: &mut Client, mut pred: F) -> ServerMsg
    where
        F: FnMut(&ServerMsg) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!left.is_zero(), "missing expected frame");
            let msg = tokio::time::timeout(left, client.recv())
                .await
                .expect("timeout")
                .expect("closed")
                .expect("frame");
            if pred(&msg) {
                return msg;
            }
        }
    }

    #[tokio::test]
    async fn runner_hub_restart_reconnects_and_same_session_takes_over() {
        use super::super::{runner, ClientOpts};
        use tokio::sync::watch;
        use tokio::time::timeout;

        let data = scratch();
        let runner_data = scratch();
        std::fs::write(runner_data.join("device"), "fiction-reconnect-device").unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let port = hub.addr.port();
        let mut stale = Client::connect("127.0.0.1", port).await.unwrap();
        stale
            .join(Join {
                name: "fiction-reconnect-owner".into(),
                token: String::new(),
                agent: true,
                editor: true,
                silent: false,
                device: "fiction-reconnect-device".into(),
                client_kind: crate::protocol::ClientKind::Desktop,
                session: runner::SESSION.into(),
            })
            .await
            .unwrap();
        until(&mut stale, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let proxy = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let runner_port = proxy.local_addr().unwrap().port();
        let (cut, cut_rx) = tokio::sync::oneshot::channel::<()>();
        let transport = tokio::spawn(async move {
            let (mut client, _) = proxy.accept().await.unwrap();
            let mut upstream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            tokio::select! {
                result = tokio::io::copy_bidirectional(&mut client, &mut upstream) =>
                    panic!("fictional transport closed before restart: {result:?}"),
                result = cut_rx => result.unwrap(),
            }
            drop(client);
            drop(upstream);
            let (mut client, _) = proxy.accept().await.unwrap();
            let mut upstream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            if let Err(error) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
                assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ),
                    "{error}"
                );
            }
        });
        let mut opts = ClientOpts {
            host: "127.0.0.1".into(),
            port: runner_port,
            token: String::new(),
            name: Some("fiction-reconnect-owner".into()),
            data: runner_data.clone(),
            edit: true,
            accept_dm: true,
            allow_tools: true,
        };
        let (stop, mut stopped) = watch::channel(false);
        let cwd = runner_data.clone();
        let process = tokio::spawn(async move {
            runner::reconnect(
                &mut opts,
                std::path::Path::new("/fiction/unused"),
                &cwd,
                &mut stopped,
            )
            .await;
        });
        let mut observer = Client::connect_chat("127.0.0.1", port, "fiction-observer", "")
            .await
            .unwrap();
        until(&mut observer, |msg| match msg {
            ServerMsg::Ok { devices, .. } | ServerMsg::Presence { devices, .. } => devices
                .iter()
                .any(|d| d.name == "fiction-reconnect-owner" && !d.sha.is_empty()),
            _ => false,
        })
        .await;
        // A superseded socket is fenced on its next inbound message, not on takeover.
        stale
            .send(ClientMsg::DeviceStatus {
                sha: "fiction-stale".into(),
                update_state: String::new(),
                deployment: None,
                update_error: String::new(),
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while matches!(stale.recv().await, Some(Ok(_))) {}
        })
        .await
        .expect("same-session runner did not take over stale connection");
        assert!(!process.is_finished());
        drop(observer);
        hub.shutdown().await;
        let restarted = timeout(Duration::from_secs(3), async {
            loop {
                match start_hub("127.0.0.1", port, String::new(), data.clone()).await {
                    Ok(hub) => break hub,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("restart fictional hub: {error}"),
                }
            }
        })
        .await
        .unwrap();
        // The in-process Hub shuts only its listener; emulate process exit on live sockets.
        cut.send(()).unwrap();
        let mut observer = Client::connect_chat("127.0.0.1", port, "fiction-observer", "")
            .await
            .unwrap();
        let present = until(&mut observer, |msg| match msg {
            ServerMsg::Ok { devices, .. } | ServerMsg::Presence { devices, .. } => {
                devices.iter().any(|d| d.name == "fiction-reconnect-owner")
            }
            _ => false,
        })
        .await;
        let devices = match present {
            ServerMsg::Ok { devices, .. } | ServerMsg::Presence { devices, .. } => devices,
            _ => unreachable!(),
        };
        let runners: Vec<_> = devices
            .iter()
            .filter(|d| d.name == "fiction-reconnect-owner")
            .collect();
        assert_eq!(runners.len(), 1);
        assert_eq!(runners[0].device, "fiction-reconnect-device");
        assert!(!process.is_finished());
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), process)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(2), transport)
            .await
            .unwrap()
            .unwrap();
        restarted.shutdown().await;
        drop(observer);
        drop(stale);
        std::fs::remove_dir_all(runner_data).unwrap();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn phone_client_chats_and_asks_the_desktop_agent() {
        let hub = start_hub("127.0.0.1", 0, "secret".into(), scratch())
            .await
            .unwrap();
        let port = hub.addr.port();

        let mut mac = Client::connect("127.0.0.1", port).await.unwrap();
        mac.join(Join {
            name: "mac".into(),
            token: "secret".into(),
            agent: true,
            editor: true,
            silent: false,
            device: "MacBook".into(),
            client_kind: rumi_core::protocol::ClientKind::Desktop,
            session: String::new(),
        })
        .await
        .unwrap();
        let ok = until(&mut mac, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(ok, ServerMsg::Ok { agents, .. }
            if agents == vec!["mac".to_string(), crate::protocol::RUMI.to_string()]));

        let mut pixel = Client::connect_chat("127.0.0.1", port, "pixel", "secret")
            .await
            .unwrap();
        let ok = until(&mut pixel, |m| matches!(m, ServerMsg::Ok { .. })).await;
        match ok {
            ServerMsg::Ok {
                name,
                agents,
                peers,
                ..
            } => {
                assert_eq!(name, "pixel");
                assert!(!agents.iter().any(|a| a == "pixel"));
                assert!(peers.iter().any(|p| p == "pixel"));
                assert!(agents.iter().any(|a| a == "mac"));
            }
            other => panic!("expected ok, got {other:?}"),
        }

        pixel.say("hello", false).await.unwrap();
        let msg = until(&mut mac, |m| matches!(m, ServerMsg::Msg { .. })).await;
        assert!(matches!(
            msg,
            ServerMsg::Msg { from, text, .. } if from == "pixel" && text == "hello"
        ));

        pixel
            .say_to("ping", true, Some("mac".into()))
            .await
            .unwrap();
        let job = until(&mut mac, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job {
            job_id,
            scope,
            asker,
            to,
            text,
            edit,
            rumi,
            ..
        } = job
        else {
            panic!("expected job");
        };
        assert_eq!(text, "ping");
        assert_eq!(asker, "pixel");
        assert!(!edit);
        assert!(!rumi);
        assert_eq!(scope, Scope::Room);
        let opening = until(&mut pixel, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Thinking, text, .. }
            if text.contains("准备处理 ping"))
        })
        .await;
        assert!(matches!(opening, ServerMsg::Prog { .. }));

        mac.send(ClientMsg::Prog {
            job_id: job_id.clone(),
            scope,
            asker: asker.clone(),
            to: to.clone(),
            phase: Phase::Thinking,
            text: "正在想".into(),
        })
        .await
        .unwrap();
        // Streaming and Replace stay on the runner. The hub does not fan them
        // out, and a queued Streaming frame would also coalesce over Thinking.
        mac.send(ClientMsg::Prog {
            job_id: job_id.clone(),
            scope,
            asker: asker.clone(),
            to: to.clone(),
            phase: Phase::Note,
            text: "先看了一眼".into(),
        })
        .await
        .unwrap();
        mac.send(ClientMsg::Prog {
            job_id: job_id.clone(),
            scope,
            asker: asker.clone(),
            to: to.clone(),
            phase: Phase::Pulse,
            text: "还在".into(),
        })
        .await
        .unwrap();

        let thinking = until(&mut pixel, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Thinking,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(
            thinking,
            ServerMsg::Prog { runner, text, .. } if runner == "mac" && text == "正在想"
        ));
        let milestone = until(&mut pixel, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Note, text, .. }
            if text == "先看了一眼")
        })
        .await;
        assert!(matches!(milestone, ServerMsg::Prog { .. }));
        let stray = tokio::time::timeout(Duration::from_millis(200), pixel.recv()).await;
        assert!(
            stray.is_err(),
            "pulse must not reach a chat client: {stray:?}"
        );
        mac.send(ClientMsg::Prog {
            job_id,
            scope,
            asker,
            to,
            phase: Phase::Done,
            text: "pong".into(),
        })
        .await
        .unwrap();
        let done = until(&mut pixel, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "pong"));

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn login_identity_syncs_mcp_config_to_another_device() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, "secret".into(), data.clone())
            .await
            .unwrap();
        let config = r#"{"mcpServers":{"fictional":{"url":"https://example.invalid"}}}"#;

        let mut first = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
        first
            .join(Join {
                name: "alice".into(),
                token: "secret".into(),
                agent: true,
                editor: true,
                silent: false,
                device: "first".into(),
                client_kind: rumi_core::protocol::ClientKind::Desktop,
                session: String::new(),
            })
            .await
            .unwrap();
        until(&mut first, |m| matches!(m, ServerMsg::Ok { .. })).await;
        first
            .send(ClientMsg::McpConfig {
                config: Some(config.into()),
            })
            .await
            .unwrap();
        assert!(matches!(
            until(&mut first, |m| matches!(m, ServerMsg::McpConfig { .. })).await,
            ServerMsg::McpConfig { config: Some(value) } if value == config
        ));

        let mut second = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
        second
            .join(Join {
                name: "alice".into(),
                token: "secret".into(),
                agent: true,
                editor: false,
                silent: false,
                device: "second".into(),
                client_kind: rumi_core::protocol::ClientKind::Desktop,
                session: String::new(),
            })
            .await
            .unwrap();
        until(&mut second, |m| matches!(m, ServerMsg::Ok { .. })).await;
        second
            .send(ClientMsg::McpConfig { config: None })
            .await
            .unwrap();
        assert!(matches!(
            until(&mut second, |m| matches!(m, ServerMsg::McpConfig { .. })).await,
            ServerMsg::McpConfig { config: Some(value) } if value == config
        ));
        assert!(data.join("mcp-configs.json").is_file());

        first
            .send(ClientMsg::Task {
                text: "uses initiator MCP".into(),
                runner: "alice".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            until(&mut first, |m| matches!(m, ServerMsg::Job { .. })).await,
            ServerMsg::Job {
                mcp_config: Some(value),
                ..
            } if value == config
        ));

        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
