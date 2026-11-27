use std::io;
use std::time::Duration;

use tokio::time::timeout;

use rumi_core::protocol::{Backend, ClientMsg, ServerMsg};
use rumi_core::wire::{read_msg, write_msg};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn write_msg_with_timeout(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    msg: &ClientMsg,
) -> io::Result<()> {
    timeout(CONNECT_TIMEOUT, write_msg(write, msg))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hub 写入超时"))?
}

pub(crate) async fn send_join_and_confirm(
    read: &mut (impl tokio::io::AsyncRead + Unpin),
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    join: &ClientMsg,
) -> Result<Vec<Backend>, String> {
    write_msg_with_timeout(write, join)
        .await
        .map_err(|e| e.to_string())?;
    let reply = timeout(CONNECT_TIMEOUT, read_msg::<ServerMsg>(read))
        .await
        .map_err(|_| "hub 登录超时".to_string())?
        .map_err(|e| e.to_string())?;
    match reply {
        ServerMsg::Ok { backends, .. } => Ok(backends),
        ServerMsg::Err { message } => Err(message),
        _ => Err("hub 未确认登录".into()),
    }
}
