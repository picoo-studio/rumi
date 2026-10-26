//! HTTP / Webhook 入口占位。
//!
//! 真实路由（`POST /assign`、`POST /webhook`）整文件落在 `feat/http-ingress`。
//! 本模块不监听、不校验 token、不把请求转成 `ClientMsg::Assign`。
//! `addr` 的 port 为 0（未开）时立即 `Ok(())`；port > 0 同样立即返回，不绑定 socket。

use std::io;
use std::net::SocketAddr;

use tokio::sync::mpsc;

/// 将来由 ingress 转成与 silent Assign 相同的派发。脚手架不发送。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReq {
    pub text: String,
    pub from: Option<String>,
    pub runner: Option<String>,
    pub to: Option<String>,
    pub wait: bool,
}

pub type DispatchTx = mpsc::Sender<DispatchReq>;

/// port 未开（0）或脚手架阶段：立即 `Ok(())`。
pub async fn serve(addr: SocketAddr, token: String, dispatch_tx: DispatchTx) -> io::Result<()> {
    let _ = (addr, token, dispatch_tx);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn port_zero_returns_ok() {
        let (tx, _rx) = mpsc::channel(1);
        let addr = SocketAddr::from(([127, 0, 0, 1], 0));
        serve(addr, String::new(), tx).await.unwrap();
    }

    #[tokio::test]
    async fn requested_port_does_not_bind() {
        let (tx, _rx) = mpsc::channel(1);
        let addr = SocketAddr::from(([127, 0, 0, 1], 9));
        serve(addr, "secret".into(), tx).await.unwrap();
    }

    #[test]
    fn dispatch_req_matches_assign_shape() {
        let req = DispatchReq {
            text: "修一下登录".into(),
            from: Some("Grok Bot".into()),
            runner: None,
            to: Some("mac".into()),
            wait: true,
        };
        assert_eq!(req.text, "修一下登录");
        assert_eq!(req.from.as_deref(), Some("Grok Bot"));
        assert!(req.runner.is_none());
        assert_eq!(req.to.as_deref(), Some("mac"));
        assert!(req.wait);
    }
}
