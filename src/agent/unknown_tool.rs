//! Unknown-tool recovery owned by Rig's native invalid-call hook.
//!
//! A wrong tool name is no longer allowed to terminate the whole agent run and
//! bounce through Rumi's outer loop. Rig offers the hook the rejected call and
//! accepts `Repair` (rename an already active MCP alias to its canonical name)
//! or `Retry` (append Rumi's structured feedback and let the same run continue).
//! Only activating a deferred MCP server still requires rebuilding the agent's
//! tool list, so that one case is deliberately declined here and handled by the
//! outer loop.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rig_agent::agent::{
    AgentHook, HookContext, InvalidToolCallAction, InvalidToolCallContext, InvalidToolCallReason,
};

use crate::prompts::runtime::{
    denied_tool_feedback, missing_tool_feedback, renamed_tool_feedback, unavailable_tool_feedback,
};
use crate::security::perm::{Lane, PermissionPolicy};

/// Read-only snapshot of the tool face used while one Rig run is in flight.
#[derive(Clone, Debug, Default)]
pub(crate) struct ToolFaceSnapshot {
    pub(crate) mcp_names: Vec<String>,
    pub(crate) active: BTreeSet<String>,
}

/// Classification shared by the in-run hook and the outer activation path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnknownToolRecovery {
    /// The canonical MCP tool exists but its server group is still deferred.
    /// The caller must rebuild the agent with that group active.
    Activate(String),
    /// The tool is already active; rename the emitted call instead of asking
    /// the model to spend another round on it.
    Repair { from: String, to: String },
    /// Tell the model what was wrong with its call and retry inside the run.
    Feedback(String),
}

/// Decide how a model-emitted unknown tool name should be recovered.
///
/// `allow_local` is only consulted for tools known to the local registry; MCP
/// tools already passed their lane/policy checks when the tool face was built.
pub(crate) fn classify_unknown_tool(
    name: &str,
    mcp_names: &[String],
    active: &BTreeSet<String>,
    allow_local: impl FnOnce(&str) -> bool,
) -> UnknownToolRecovery {
    if let Some(canonical) = canonical_mcp_name(name, mcp_names) {
        if !active.contains(&canonical) {
            return UnknownToolRecovery::Activate(canonical);
        }
        if canonical != name {
            return UnknownToolRecovery::Repair {
                from: name.to_owned(),
                to: canonical,
            };
        }
        return UnknownToolRecovery::Feedback(unavailable_tool_feedback(&canonical));
    }
    let feedback = if !crate::agent::tools::tool_exists_in_system(name) {
        missing_tool_feedback(name)
    } else if !allow_local(name) {
        denied_tool_feedback(name)
    } else {
        unavailable_tool_feedback(name)
    };
    UnknownToolRecovery::Feedback(feedback)
}

/// 调用名 → 已装载的 MCP 工具名。先精确匹配；旧卡／旧提示词里的裸工具名
/// （`send` 而不是 `mcp_demo_send`）只在唯一命中时认，且不与本机工具抢名字。
fn canonical_mcp_name(name: &str, mcp_names: &[String]) -> Option<String> {
    if mcp_names.iter().any(|candidate| candidate == name) {
        return Some(name.to_owned());
    }
    if crate::agent::tools::tool_exists_in_system(name) {
        return None;
    }
    let suffix = format!("_{name}");
    let mut hits = mcp_names
        .iter()
        .filter(|candidate| candidate.ends_with(&suffix));
    let first = hits.next()?;
    hits.next().is_none().then(|| first.clone())
}

/// Rig `AgentHook` that resolves recoverable unknown tool names inside the run.
pub(crate) struct UnknownToolHook {
    snapshot: ToolFaceSnapshot,
    lane: Lane,
    /// Feedback already delivered to the model. Shared with the outer loop so a
    /// repeated wrong name reaches the same terminal error as before.
    delivered: Arc<Mutex<HashSet<String>>>,
    /// 会话轮（系统唤醒回执轮除外）里被权限拒绝的本机工具立即交回外层当轮提示，
    /// 不先让模型收到一次反馈再空转一轮。
    deny_to_outer: bool,
}

impl UnknownToolHook {
    pub(crate) fn new(
        snapshot: ToolFaceSnapshot,
        lane: Lane,
        delivered: Arc<Mutex<HashSet<String>>>,
        deny_to_outer: bool,
    ) -> Self {
        Self {
            snapshot,
            lane,
            delivered,
            deny_to_outer,
        }
    }
}

impl AgentHook for UnknownToolHook {
    async fn on_invalid_tool_call(
        &self,
        _ctx: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        if !matches!(event.reason, InvalidToolCallReason::UnknownTool) {
            return None;
        }
        if self.deny_to_outer
            && crate::agent::tools::tool_exists_in_system(&event.tool_name)
            && !crate::security::perm::load(crate::data_dir(), self.lane).allow(&event.tool_name)
        {
            return Some(InvalidToolCallAction::fail());
        }
        let recovery = classify_unknown_tool(
            &event.tool_name,
            &self.snapshot.mcp_names,
            &self.snapshot.active,
            |name| crate::security::perm::load(crate::data_dir(), self.lane).allow(name),
        );
        match recovery {
            // The agent was built with a fixed tool list. Declining hands this
            // case back to Rig's fail policy; the outer loop sees the original
            // UnknownToolCall error, activates the server group and reruns.
            UnknownToolRecovery::Activate(_) => None,
            UnknownToolRecovery::Repair { to, .. }
                if event.available_tools.iter().any(|name| name == &to) =>
            {
                Some(InvalidToolCallAction::repair(to))
            }
            UnknownToolRecovery::Repair { from, to } => {
                let feedback = renamed_tool_feedback(&from, &to);
                self.retry_once(feedback)
            }
            UnknownToolRecovery::Feedback(feedback) => self.retry_once(feedback),
        }
    }
}

impl UnknownToolHook {
    fn retry_once(&self, feedback: String) -> Option<InvalidToolCallAction> {
        let mut delivered = self.delivered.lock().unwrap();
        if !delivered.insert(feedback.clone()) {
            // Same correction was already given and the model repeated it.
            // Fail with UnknownToolCall; the outer loop maps it to the original
            // user-facing error instead of looping forever.
            return Some(InvalidToolCallAction::fail());
        }
        Some(InvalidToolCallAction::retry(feedback))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_activation_repair_and_feedback() {
        let mcp = vec!["mcp_demo_send".to_string(), "mcp_demo_read".to_string()];
        let active = BTreeSet::from(["mcp_demo_send".to_string()]);
        assert_eq!(
            classify_unknown_tool("mcp_demo_read", &mcp, &active, |_| unreachable!()),
            UnknownToolRecovery::Activate("mcp_demo_read".into())
        );
        assert_eq!(
            classify_unknown_tool("send", &mcp, &active, |_| unreachable!()),
            UnknownToolRecovery::Repair {
                from: "send".into(),
                to: "mcp_demo_send".into()
            }
        );
        assert_eq!(
            classify_unknown_tool("read", &mcp, &active, |_| false),
            UnknownToolRecovery::Feedback(denied_tool_feedback("read"))
        );
        assert_eq!(
            classify_unknown_tool("ghost", &mcp, &active, |_| unreachable!()),
            UnknownToolRecovery::Feedback(missing_tool_feedback("ghost"))
        );
    }

    #[test]
    fn ambiguous_bare_mcp_name_is_not_repaired() {
        let mcp = vec!["mcp_demo_send".to_string(), "mcp_other_send".to_string()];
        assert_eq!(
            classify_unknown_tool("send", &mcp, &BTreeSet::new(), |_| unreachable!()),
            UnknownToolRecovery::Feedback(missing_tool_feedback("send"))
        );
    }
}
