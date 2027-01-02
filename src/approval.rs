//! 变更类工具的确认：默认 TUI 里写/改/删/shell 执行前停一下，等用户按 y/a/n；
//! 头部模式（`Approval::allow_all`）与配置切回全权时直接放行。确认请求放在共享槽里，
//! TUI 事件循环每帧读它、按键回 `Decision`；同一时刻只挂一个请求（后面的排队）。

use std::sync::{Arc, Mutex};

use rig_core::tool::ToolExecutionError;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision { AllowOnce, AllowSession, Deny }

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Prompt { pub(crate) id: u64, pub(crate) title: String, pub(crate) detail: String }

#[derive(Clone)]
pub(crate) struct Approval {
    inner: Arc<Inner>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

struct Inner { state: Mutex<State> }

#[derive(Default)]
struct State {
    session_allowed: bool,
    always: bool,
    next_id: u64,
    pending: Option<Pending>,
}

struct Pending { prompt: Prompt, reply: oneshot::Sender<Decision> }

impl Approval {
    /// `ask == false` 时等同于全权（headless、或配置 `approval: "full"`）。
    pub(crate) fn new(ask: bool) -> Self {
        Self { inner: Arc::new(Inner { state: Mutex::new(State { always: !ask, ..Default::default() }) }), gate: Arc::new(tokio::sync::Mutex::new(())) }
    }

    pub(crate) fn allow_all() -> Self { Self::new(false) }

    /// 当前挂着的确认请求（TUI 每帧/每 tick 拉一次）。
    pub(crate) fn current(&self) -> Option<Prompt> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).pending.as_ref().map(|p| p.prompt.clone())
    }

    /// 用户按键回的决定；返回是否真有挂起的请求被答复。
    pub(crate) fn answer(&self, decision: Decision) -> bool {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = st.pending.take() else { return false; };
        if decision == Decision::AllowSession { st.session_allowed = true; }
        let _ = pending.reply.send(decision);
        true
    }

    /// 本轮结束/取消时清掉挂着的请求：工具那头收到「拒绝」醒来退出。
    pub(crate) fn cancel(&self) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pending) = st.pending.take() { let _ = pending.reply.send(Decision::Deny); }
    }

    /// 工具执行前问一句；全权/本会话已放行/headless 直接过。
    pub(crate) async fn ask(&self, title: &str, detail: &str) -> Result<(), ToolExecutionError> {
        {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.always || st.session_allowed { return Ok(()); }
        }
        let _gate = self.gate.lock().await;
        let rx = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.always || st.session_allowed { return Ok(()); }
            if st.pending.is_some() { return Err(ToolExecutionError::invalid_args("已有待确认的操作，稍后再试")); }
            st.next_id += 1;
            let id = st.next_id;
            let (tx, rx) = oneshot::channel();
            st.pending = Some(Pending { prompt: Prompt { id, title: title.to_string(), detail: detail.to_string() }, reply: tx });
            rx
        };
        let decision = rx.await.unwrap_or(Decision::Deny);
        match decision {
            Decision::AllowOnce | Decision::AllowSession => Ok(()),
            Decision::Deny => Err(ToolExecutionError::invalid_args(format!(
                "用户拒绝了 {title}（{detail}）——先停下：问用户要不要继续或换个办法，不要改参数再试同一条命令"
            ))),
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn asks_then_allows_once() {
        let a = Approval::new(true);
        let a2 = a.clone();
        let h = tokio::spawn(async move { a2.ask("执行 shell？", "echo hi").await });
        loop {
            if a.current().is_some() { break; }
            tokio::task::yield_now().await;
        }
        assert!(a.answer(Decision::AllowOnce));
        assert!(h.await.unwrap().is_ok());
        assert!(!a.answer(Decision::AllowOnce), "没有挂着的请求了");
    }

    #[tokio::test]
    async fn allow_session_sticks_and_deny_fails() {
        let a = Approval::new(true);
        let a2 = a.clone();
        let h = tokio::spawn(async move { a2.ask("删除文件", "x").await });
        loop { if a.current().is_some() { break; } tokio::task::yield_now().await; }
        a.answer(Decision::AllowSession);
        assert!(h.await.unwrap().is_ok());
        assert!(a.ask("删除文件", "y").await.is_ok(), "本会话已放行，不再问");
        let b = Approval::new(true);
        let b2 = b.clone();
        let h = tokio::spawn(async move { b2.ask("写入文件", "z").await });
        loop { if b.current().is_some() { break; } tokio::task::yield_now().await; }
        b.answer(Decision::Deny);
        let msg = format!("{}", h.await.unwrap().unwrap_err());
        assert!(msg.contains("先停下"), "被拒后要给「先停下确认」的提示：{msg}");
        assert!(Approval::allow_all().ask("x", "y").await.is_ok());
        assert!(Approval::new(false).ask("x", "y").await.is_ok());
    }
}
