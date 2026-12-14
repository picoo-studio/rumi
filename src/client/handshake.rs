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

/// 登录失败的两档：只有 `Transient` 值得换下一个候选 hub。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JoinFail {
    /// 连不上、写不出去、等不到确认：换候选有意义。
    Transient(String),
    /// hub 明确拒绝（口令不对、名字不合法）：换候选只会把配置错误掩盖成"降级成功"。
    Refused(String),
}

impl JoinFail {
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::Transient(message) | Self::Refused(message) => message,
        }
    }
}

impl From<JoinFail> for String {
    fn from(fail: JoinFail) -> Self {
        fail.message()
    }
}

pub(crate) async fn send_join_and_confirm(
    read: &mut (impl tokio::io::AsyncRead + Unpin),
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    join: &ClientMsg,
) -> Result<Vec<Backend>, JoinFail> {
    match join_reply(read, write, join).await? {
        ServerMsg::Ok { backends, .. } => Ok(backends),
        _ => unreachable!("join_reply returns only a welcome on success"),
    }
}

pub(crate) async fn join_reply(
    read: &mut (impl tokio::io::AsyncRead + Unpin),
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    join: &ClientMsg,
) -> Result<ServerMsg, JoinFail> {
    write_msg_with_timeout(write, join)
        .await
        .map_err(|e| JoinFail::Transient(e.to_string()))?;
    let reply = timeout(CONNECT_TIMEOUT, read_msg::<ServerMsg>(read))
        .await
        .map_err(|_| JoinFail::Transient("hub 登录超时".to_string()))?
        .map_err(|e| JoinFail::Transient(e.to_string()))?;
    match reply {
        ServerMsg::Ok { .. } => Ok(reply),
        ServerMsg::Err { message } => Err(JoinFail::Refused(message)),
        _ => Err(JoinFail::Transient("hub 未确认登录".into())),
    }
}
