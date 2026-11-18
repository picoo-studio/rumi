//! Idle sessions must keep exchanging traffic so remote sockets stay up.

use super::*;
use crate::test_util::scratch;
use crate::wire::{read_msg, write_msg};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn idle_joined_session_receives_keepalive_ping() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let sock = TcpStream::connect(hub.addr).await.unwrap();
    let (mut r, mut w) = sock.into_split();
    write_msg(
        &mut w,
        &ClientMsg::Join {
            name: "alice-fiction".into(),
            token: String::new(),
            agent: false,
            editor: false,
            silent: false,
            device: "fiction-laptop".into(),
            client_kind: ClientKind::Desktop,
            session: "fiction-session".into(),
        },
    )
    .await
    .unwrap();

    let first = timeout(Duration::from_secs(2), read_msg(&mut r))
        .await
        .expect("join reply timeout")
        .expect("join reply");
    assert!(
        matches!(first, ServerMsg::Ok { .. }),
        "unexpected join reply: {first:?}"
    );

    let ping = timeout(Duration::from_secs(15), async {
        loop {
            let msg = read_msg(&mut r).await.expect("session closed before ping");
            if matches!(msg, ServerMsg::DevicePing { .. }) {
                return msg;
            }
        }
    })
    .await
    .expect("keepalive ping not received within 15s");
    assert!(matches!(ping, ServerMsg::DevicePing { .. }));

    if let ServerMsg::DevicePing { id } = ping {
        write_msg(&mut w, &ClientMsg::DevicePong { id })
            .await
            .unwrap();
    }
}
