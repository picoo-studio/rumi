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
