//! Async TCP client for a rumi hub.
//!
//! Chat-only callers join with [`Join::chat`]. That sets `agent` and `editor`
//! to false, so the phone does not register a copilot and does not take the
//! workspace. The desktop `rumi --edit` client still owns Copilot.

use std::io::{self, ErrorKind};

use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::protocol::{valid_name, ClientKind, ClientMsg, ServerMsg};
use crate::wire::{read_msg, skippable_frame, write_msg};

const OUT_CAP: usize = 32;

/// Who is joining, and whether this process may run Copilot or edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub name: String,
    pub token: String,
    /// Desktop clients set this so the name can be `@`'d as a copilot.
    /// Phone clients leave it false.
    pub agent: bool,
    /// Workspace owner. Phone clients leave it false.
    pub editor: bool,
    /// Invisible dispatcher. Not a peer. May only assign.
    pub silent: bool,
    /// Stable label (`MacBook`, `Pixel`). Empty if this client has none.
    /// The hub uses it to tell a reconnect from a second device. It is not a login.
    pub device: String,
    /// Desktop, phone, or unknown. [`Join::chat`] is a phone.
    pub client_kind: ClientKind,
    /// Per-process seat. Empty means the legacy one-socket rule for this device.
    pub session: String,
}

impl Join {
    /// Chat only. Does not claim a copilot or the rumi workspace.
    pub fn chat(name: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            token: token.into(),
            agent: false,
            editor: false,
            silent: false,
            device: String::new(),
            client_kind: ClientKind::Phone,
            session: String::new(),
        }
    }

    /// Dispatcher. Does not enter the room. May only [`Client::assign`].
    /// Device fields are ignored by the hub: a silent join is not a peer.
    pub fn silent(token: impl Into<String>) -> Self {
        Self {
            name: "send".into(),
            token: token.into(),
            agent: false,
            editor: false,
            silent: true,
            device: String::new(),
            client_kind: ClientKind::Unknown,
            session: String::new(),
        }
    }
}

/// Connected hub session.
///
/// [`Client::recv`] yields [`ServerMsg`] until the socket ends. Unknown JSON
/// objects are skipped: the length prefix keeps the stream aligned, matching
/// the desktop client. A frame larger than the protocol limit is a hard error.
pub struct Client {
    tx: mpsc::Sender<ClientMsg>,
    rx: mpsc::UnboundedReceiver<io::Result<ServerMsg>>,
    task: JoinHandle<()>,
}

impl Client {
    pub async fn connect(host: &str, port: u16) -> io::Result<Self> {
        let sock = TcpStream::connect((host, port)).await?;
        crate::tcp::tune_socket(&sock);
        let (read, write) = sock.into_split();
        let (tx, out_rx) = mpsc::channel(OUT_CAP);
        let (in_tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(pump(read, write, out_rx, in_tx));
        Ok(Self { tx, rx, task })
    }

    /// Connect and send a chat-only [`Join`] (`agent = false`, `editor = false`).
    ///
    /// The first [`ServerMsg`] is `Ok` or `Err`. Read it with [`Client::recv`].
    pub async fn connect_chat(host: &str, port: u16, name: &str, token: &str) -> io::Result<Self> {
        let client = Self::connect(host, port).await?;
        client.join(Join::chat(name, token)).await?;
        Ok(client)
    }

    /// Connect as an invisible dispatcher. The first [`ServerMsg`] is `Ok` or `Err`.
    pub async fn connect_silent(host: &str, port: u16, token: &str) -> io::Result<Self> {
        let client = Self::connect(host, port).await?;
        client.join(Join::silent(token)).await?;
        Ok(client)
    }

    pub async fn join(&self, join: Join) -> io::Result<()> {
        let name = join.name.trim();
        if !valid_name(name) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "名字 1-24，不能有空格或 /",
            ));
        }
        self.send(ClientMsg::Join {
            name: name.to_string(),
            token: join.token,
            agent: join.agent,
            editor: join.editor,
            silent: join.silent,
            device: join.device,
            client_kind: join.client_kind,
            session: join.session,
        })
        .await
    }

    /// Room message. `ask` asks the sender's own copilot when `runner` is empty.
    /// A phone has none: pass the desktop agent's name through [`Client::say_to`].
    pub async fn say(&self, text: impl Into<String>, ask: bool) -> io::Result<()> {
        self.say_to(text, ask, None).await
    }

    /// Dispatch a job. No chat line. `from` is the asker label. `to` set means a DM.
    pub async fn assign(
        &self,
        text: impl Into<String>,
        from: impl Into<String>,
        runner: Option<String>,
        to: Option<String>,
    ) -> io::Result<()> {
        self.assign_with(text, from, runner, to, None, None).await
    }

    /// [`Client::assign`] plus the closed loop. `loop_on` omitted leaves the hub default.
    /// `loop_max` is retained for compatibility and no longer limits execution.
    pub async fn assign_with(
        &self,
        text: impl Into<String>,
        from: impl Into<String>,
        runner: Option<String>,
        to: Option<String>,
        loop_on: Option<bool>,
        loop_max: Option<u32>,
    ) -> io::Result<()> {
        self.assign_task_with(
            text,
            from,
            runner,
            to,
            loop_on,
            loop_max,
            None,
            Vec::new(),
            Vec::new(),
        )
        .await
    }

    /// [`Client::assign_with`] plus scheduling controls for managed tasks.
    pub async fn assign_task_with(
        &self,
        text: impl Into<String>,
        from: impl Into<String>,
        runner: Option<String>,
        to: Option<String>,
        loop_on: Option<bool>,
        loop_max: Option<u32>,
        priority: Option<i32>,
        resources: Vec<String>,
        depends_on: Vec<String>,
    ) -> io::Result<()> {
        let from = from.into();
        let from = if from.is_empty() { None } else { Some(from) };
        self.send(ClientMsg::Assign {
            text: text.into(),
            runner: runner.filter(|r| !r.is_empty()),
            from,
            priority,
            resources,
            depends_on,
            to: to.filter(|t| !t.is_empty()),
            loop_on,
            loop_max,
        })
        .await
    }

    /// Room message. `runner` is whose copilot answers. Empty means the sender.
    pub async fn say_to(
        &self,
        text: impl Into<String>,
        ask: bool,
        runner: Option<String>,
    ) -> io::Result<()> {
        let runner = runner.filter(|r| !r.is_empty());
        self.send(ClientMsg::Say {
            text: text.into(),
            ask,
            runner,
            id: String::new(),
        })
        .await
    }

    pub async fn dm(
        &self,
        to: impl Into<String>,
        text: impl Into<String>,
        ask: bool,
    ) -> io::Result<()> {
        self.send(ClientMsg::Dm {
            to: to.into(),
            text: text.into(),
            ask,
            id: String::new(),
        })
        .await
    }

    pub async fn rename(&self, name: impl Into<String>) -> io::Result<()> {
        self.send(ClientMsg::Rename { name: name.into() }).await
    }

    /// Any client message, including `Prog`, `Grant`, `Mount`, and `Rumi`.
    /// Phone UIs should not send those. Copilot stays on the desktop client.
    pub async fn send(&self, msg: ClientMsg) -> io::Result<()> {
        self.tx.send(msg).await.map_err(|_| closed())
    }

    /// Next hub message.
    ///
    /// `None` means the reader has stopped. `Some(Err)` is a hard socket or
    /// frame error; further calls return `None`.
    pub async fn recv(&mut self) -> Option<io::Result<ServerMsg>> {
        self.rx.recv().await
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn closed() -> io::Error {
    io::Error::new(ErrorKind::BrokenPipe, "connection closed")
}

async fn pump(
    mut read: OwnedReadHalf,
    mut write: OwnedWriteHalf,
    mut outgoing: mpsc::Receiver<ClientMsg>,
    incoming: mpsc::UnboundedSender<io::Result<ServerMsg>>,
) {
    'connection: loop {
        // read_exact is not cancellation-safe: keep this future across outgoing messages.
        let received = read_msg::<ServerMsg>(&mut read);
        tokio::pin!(received);
        loop {
            tokio::select! {
                biased;
                msg = outgoing.recv() => {
                    match msg {
                        Some(msg) => {
                            if let Err(e) = write_msg(&mut write, &msg).await {
                                let _ = incoming.send(Err(e));
                                break 'connection;
                            }
                        }
                        None => break 'connection,
                    }
                }
                msg = &mut received => {
                    match msg {
                        Ok(msg) => {
                            if let ServerMsg::DevicePing { id } = &msg {
                                if let Err(e) = write_msg(
                                    &mut write,
                                    &ClientMsg::DevicePong { id: id.clone() },
                                )
                                .await
                                {
                                    let _ = incoming.send(Err(e));
                                    break 'connection;
                                }
                            }
                            if incoming.send(Ok(msg)).is_err() {
                                break 'connection;
                            }
                        }
                        Err(e) if skippable_frame(&e) => continue 'connection,
                        Err(e) => {
                            let _ = incoming.send(Err(e));
                            break 'connection;
                        }
                    }
                    continue 'connection;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientKind, Hist, Phase, Scope};
    use crate::wire::{read_msg, write_msg};
    use std::{future::Future, task::Poll};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::time::{timeout, Duration};

    async fn next(client: &mut Client) -> ServerMsg {
        timeout(Duration::from_secs(2), client.recv())
            .await
            .expect("timeout")
            .expect("closed")
            .expect("frame")
    }

    #[tokio::test]
    async fn outgoing_messages_preserve_partial_incoming_frames() {
        let frame = crate::wire::frame_of(&ServerMsg::Sys {
            text: "fragmented".into(),
            ts: 1700000000000,
        })
        .unwrap();
        let body_cut = frame.windows(4).position(|w| w == b"\":17").unwrap();
        for cut in [body_cut, 1, 2, 3, 4, frame.len() - 1] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (client, accepted) = tokio::join!(
                TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept()
            );
            let (read, write) = client.unwrap().into_split();
            let (mut server_read, mut server_write) = accepted.unwrap().0.into_split();
            server_write.write_all(&frame[..cut]).await.unwrap();
            read.readable().await.unwrap();
            let (tx, rx) = mpsc::channel(2);
            let (incoming, mut events) = mpsc::unbounded_channel();
            let network = pump(read, write, rx, incoming);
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
            timeout(Duration::from_secs(3), async {
                tokio::join!(&mut network, server);
            })
            .await
            .expect("fragmented exchange timed out");
            let first = events.try_recv().unwrap();
            assert!(
                matches!(
                    first,
                    Ok(ServerMsg::Sys { ref text, ts: 1700000000000 }) if text == "fragmented"
                ),
                "lost partial frame at byte {cut}: {first:?}"
            );
            assert!(matches!(
                events.try_recv().unwrap().unwrap(),
                ServerMsg::Sys { text, ts: 2 } if text == "still aligned"
            ));
            assert_eq!(
                events.try_recv().unwrap().unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }
    }

    #[tokio::test]
    async fn chat_client_streams_server_msg() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut read, mut write) = sock.into_split();
            let join: ClientMsg = read_msg(&mut read).await.unwrap();
            assert!(matches!(
                join,
                ClientMsg::Join {
                    ref name,
                    ref token,
                    agent: false,
                    editor: false,
                    silent: false,
                    ref device,
                    client_kind: ClientKind::Phone,
                    ..
                } if name == "pixel" && token == "secret" && device.is_empty()
            ));
            write_msg(
                &mut write,
                &ServerMsg::Ok {
                    name: "pixel".into(),
                    active_jobs: None,
                    peers: vec!["pixel".into()],
                    agents: vec![],
                    room: vec![Hist::Sys {
                        text: "pixel 进入".into(),
                        ts: 1,
                    }],
                    dm: vec![],
                    owned: vec![],
                    devices: vec![],
                    backends: vec![],
                },
            )
            .await
            .unwrap();
            let say: ClientMsg = read_msg(&mut read).await.unwrap();
            assert!(matches!(
                say,
                ClientMsg::Say {
                    ref text,
                    ask: true,
                    ref runner,
                    ..
                } if text == "ping" && runner.as_deref() == Some("mac")
            ));
            let dm: ClientMsg = read_msg(&mut read).await.unwrap();
            assert!(matches!(
                dm,
                ClientMsg::Dm { ref to, ref text, ask: false,
                    ..
                } if to == "mac" && text == "psst"
            ));
            let phases = [
                (Phase::Thinking, "正在想"),
                (Phase::Streaming, "hel"),
                (Phase::Replace, "hello"),
                (Phase::Note, "看了一眼"),
                (Phase::Pulse, "还在"),
                (Phase::Done, "hello"),
            ];
            for (phase, text) in phases {
                write_msg(
                    &mut write,
                    &ServerMsg::Prog {
                        job_id: "job".into(),
                        scope: Scope::Room,
                        asker: "pixel".into(),
                        runner: "mac".into(),
                        to: None,
                        phase,
                        text: text.into(),
                        ts: 2,
                    },
                )
                .await
                .unwrap();
            }
            let junk = br#"{"t":"not-a-message"}"#;
            let mut frame = Vec::with_capacity(4 + junk.len());
            frame.extend_from_slice(&(junk.len() as u32).to_le_bytes());
            frame.extend_from_slice(junk);
            write.write_all(&frame).await.unwrap();
            write_msg(
                &mut write,
                &ServerMsg::Sys {
                    text: "still".into(),
                    ts: 3,
                },
            )
            .await
            .unwrap();
        });

        let mut client = Client::connect_chat("127.0.0.1", port, "pixel", "secret")
            .await
            .unwrap();
        assert!(
            matches!(next(&mut client).await, ServerMsg::Ok { ref name, .. } if name == "pixel")
        );
        client
            .say_to("ping", true, Some("mac".into()))
            .await
            .unwrap();
        client.dm("mac", "psst", false).await.unwrap();
        let want = [
            Phase::Thinking,
            Phase::Streaming,
            Phase::Replace,
            Phase::Note,
            Phase::Pulse,
            Phase::Done,
        ];
        for phase in want {
            let msg = next(&mut client).await;
            assert!(matches!(msg, ServerMsg::Prog { phase: got, .. } if got == phase));
        }
        assert!(
            matches!(next(&mut client).await, ServerMsg::Sys { ref text, .. } if text == "still")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bad_name_does_not_connect_the_join() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut read, _write) = sock.into_split();
            match timeout(Duration::from_millis(300), read_msg::<ClientMsg>(&mut read)).await {
                Ok(Ok(msg)) => panic!("invalid name must not be written: {msg:?}"),
                _ => {}
            }
        });
        let client = Client::connect("127.0.0.1", port).await.unwrap();
        let err = client.join(Join::chat("a b", "")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        drop(client);
        server.await.unwrap();
    }
}
