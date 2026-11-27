use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, OutcomeAction, OutcomeEvent, RequestPatch,
};
use rig_core::completion::Document;
use rig_core::effect::EffectKind;
use rig_core::error::{ErrorKind, ErrorReport};
use rig_core::message::ToolChoice;

use crate::agent::local_model::ChatConfig;

pub(crate) const DEFAULT_SOFT_TURN_LIMIT: usize = 25;
pub(crate) const DEFAULT_HARD_TURN_LIMIT: usize = 35;
pub(crate) const DEFAULT_RUN_TIMEOUT_SECS: u64 = 600;
pub(crate) const DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT: usize = 3;
pub(crate) const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60;
pub(crate) const DEFAULT_SHELL_TIMEOUT_MAX_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShellTimeoutSettings {
    pub default_secs: u64,
    pub max_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BrakeSettings {
    pub soft_turn_limit: usize,
    pub hard_turn_limit: usize,
    pub run_timeout_secs: u64,
    pub consecutive_tool_fail_limit: usize,
    pub shell_timeout_secs: u64,
    pub shell_timeout_max_secs: u64,
}

impl Default for BrakeSettings {
    fn default() -> Self {
        Self {
            soft_turn_limit: DEFAULT_SOFT_TURN_LIMIT,
            hard_turn_limit: DEFAULT_HARD_TURN_LIMIT,
            run_timeout_secs: DEFAULT_RUN_TIMEOUT_SECS,
            consecutive_tool_fail_limit: DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT,
            shell_timeout_secs: DEFAULT_SHELL_TIMEOUT_SECS,
            shell_timeout_max_secs: DEFAULT_SHELL_TIMEOUT_MAX_SECS,
        }
    }
}

impl BrakeSettings {
    pub(crate) fn from_config(config: &ChatConfig) -> Self {
        let mut settings = Self {
            soft_turn_limit: config.soft_turn_limit,
            hard_turn_limit: config.hard_turn_limit,
            run_timeout_secs: config.run_timeout_secs,
            consecutive_tool_fail_limit: config.consecutive_tool_fail_limit,
            shell_timeout_secs: config.shell_timeout_secs,
            shell_timeout_max_secs: config.shell_timeout_max_secs,
        };
        settings.clamp();
        settings
    }

    pub(crate) fn shell_timeout(self) -> ShellTimeoutSettings {
        ShellTimeoutSettings {
            default_secs: self.shell_timeout_secs,
            max_secs: self.shell_timeout_max_secs,
        }
    }

    fn clamp(&mut self) {
        if self.soft_turn_limit == 0 {
            self.soft_turn_limit = DEFAULT_SOFT_TURN_LIMIT;
        }
        if self.hard_turn_limit == 0 {
            self.hard_turn_limit = DEFAULT_HARD_TURN_LIMIT;
        }
        if self.soft_turn_limit >= self.hard_turn_limit {
            self.soft_turn_limit = DEFAULT_SOFT_TURN_LIMIT;
            self.hard_turn_limit = DEFAULT_HARD_TURN_LIMIT;
        }
        if self.run_timeout_secs == 0 {
            self.run_timeout_secs = DEFAULT_RUN_TIMEOUT_SECS;
        }
        if self.consecutive_tool_fail_limit == 0 {
            self.consecutive_tool_fail_limit = DEFAULT_CONSECUTIVE_TOOL_FAIL_LIMIT;
        }
        if self.shell_timeout_secs == 0 {
            self.shell_timeout_secs = DEFAULT_SHELL_TIMEOUT_SECS;
        }
        if self.shell_timeout_max_secs == 0 {
            self.shell_timeout_max_secs = DEFAULT_SHELL_TIMEOUT_MAX_SECS;
        }
        if self.shell_timeout_max_secs < self.shell_timeout_secs {
            self.shell_timeout_secs = DEFAULT_SHELL_TIMEOUT_SECS;
            self.shell_timeout_max_secs = DEFAULT_SHELL_TIMEOUT_MAX_SECS;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrakeReason {
    HardTurnLimit,
    RunTimeout,
    ConsecutiveToolFailures,
}

impl BrakeReason {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::HardTurnLimit => "硬轮次上限",
            Self::RunTimeout => "总耗时上限",
            Self::ConsecutiveToolFailures => "连续工具失败",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BrakeController {
    state: Arc<Mutex<BrakeState>>,
}

impl BrakeController {
    pub(crate) fn new(settings: BrakeSettings) -> Self {
        Self {
            state: Arc::new(Mutex::new(BrakeState::new(settings))),
        }
    }

    pub(crate) fn hook(&self) -> BrakeHook {
        BrakeHook {
            state: Arc::clone(&self.state),
        }
    }

    pub(crate) fn reason(&self) -> Option<BrakeReason> {
        self.state.lock().unwrap().forced_reason
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BrakeHook {
    state: Arc<Mutex<BrakeState>>,
}

impl AgentHook for BrakeHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        _event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let mut state = self.state.lock().unwrap();
        match state.on_completion_call() {
            CompletionPlan::Continue => CompletionCallAction::Continue,
            CompletionPlan::SoftHint => {
                CompletionCallAction::patch(RequestPatch::new().context(soft_limit_context(
                    state.settings.soft_turn_limit,
                    state.settings.hard_turn_limit,
                )))
            }
            CompletionPlan::ForceClose(reason) => {
                CompletionCallAction::patch(force_close_patch(reason))
            }
            CompletionPlan::AlreadyForced => CompletionCallAction::Continue,
        }
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let mut state = self.state.lock().unwrap();
        state.check_timeout();
        if matches!(event.kind, EffectKind::ToolCall { .. }) {
            if let Some(reason) = state.forced_reason {
                return DispatchAction::deny(ErrorReport::new(
                    ErrorKind::Denied,
                    format!(
                        "已触发{}刹车，停止新的工具调用，请直接输出总结。",
                        reason.label()
                    ),
                ));
            }
        }
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if !matches!(event.kind, EffectKind::ToolCall { .. }) {
            return OutcomeAction::Proceed;
        }
        let failed = event.outcome.is_err() || event.tool_result().is_some_and(|r| r.is_error());
        let mut state = self.state.lock().unwrap();
        state.on_tool_outcome(failed);
        OutcomeAction::Proceed
    }
}

#[derive(Debug)]
struct BrakeState {
    settings: BrakeSettings,
    started_at: Instant,
    completion_turn: usize,
    soft_hint_sent: bool,
    forced_reason: Option<BrakeReason>,
    close_patch_sent: bool,
    consecutive_tool_failures: usize,
}

impl BrakeState {
    fn new(settings: BrakeSettings) -> Self {
        Self {
            settings,
            started_at: Instant::now(),
            completion_turn: 0,
            soft_hint_sent: false,
            forced_reason: None,
            close_patch_sent: false,
            consecutive_tool_failures: 0,
        }
    }

    fn check_timeout(&mut self) {
        if self.forced_reason.is_none()
            && self.started_at.elapsed() >= Duration::from_secs(self.settings.run_timeout_secs)
        {
            self.forced_reason = Some(BrakeReason::RunTimeout);
        }
    }

    fn on_completion_call(&mut self) -> CompletionPlan {
        self.completion_turn = self.completion_turn.saturating_add(1);
        self.check_timeout();
        if self.forced_reason.is_none() && self.completion_turn >= self.settings.hard_turn_limit {
            self.forced_reason = Some(BrakeReason::HardTurnLimit);
        }
        if let Some(reason) = self.forced_reason {
            if self.close_patch_sent {
                return CompletionPlan::AlreadyForced;
            }
            self.close_patch_sent = true;
            return CompletionPlan::ForceClose(reason);
        }
        if !self.soft_hint_sent && self.completion_turn == self.settings.soft_turn_limit {
            self.soft_hint_sent = true;
            return CompletionPlan::SoftHint;
        }
        CompletionPlan::Continue
    }

    fn on_tool_outcome(&mut self, failed: bool) {
        if failed {
            self.consecutive_tool_failures = self.consecutive_tool_failures.saturating_add(1);
        } else {
            self.consecutive_tool_failures = 0;
        }
        if self.forced_reason.is_none()
            && self.consecutive_tool_failures >= self.settings.consecutive_tool_fail_limit
        {
            self.forced_reason = Some(BrakeReason::ConsecutiveToolFailures);
        }
        self.check_timeout();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionPlan {
    Continue,
    SoftHint,
    ForceClose(BrakeReason),
    AlreadyForced,
}

fn soft_limit_context(soft: usize, hard: usize) -> Document {
    Document {
        id: "rumi-brake-soft-limit".into(),
        text: format!(
            "你已接近本轮轮次上限（第 {soft} 轮，硬上限 {hard}）。请立即收敛，优先整理已有信息，避免继续发散探索。"
        ),
        additional_props: HashMap::new(),
    }
}

fn force_close_patch(reason: BrakeReason) -> RequestPatch {
    RequestPatch::new()
        .tool_choice(ToolChoice::None)
        .active_tools(Vec::<String>::new())
        .context(force_close_context(reason))
}

fn force_close_context(reason: BrakeReason) -> Document {
    Document {
        id: "rumi-brake-force-close".into(),
        text: format!(
            "已触发{}刹车。禁止继续调用工具。请直接输出中文收口总结，明确：1) 已完成什么；2) 卡在哪里；3) 下一步建议。",
            reason.label()
        ),
        additional_props: HashMap::new(),
    }
}

pub(crate) fn rig_max_turns(settings: BrakeSettings) -> usize {
    settings.hard_turn_limit.saturating_add(1)
}

pub(crate) fn close_fallback_text(reason: BrakeReason) -> String {
    format!(
        "已触发{}刹车，已停止继续调工具。本轮未拿到完整收口内容，请基于现有信息继续下一步。",
        reason.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_match_product_limits() {
        let settings = BrakeSettings::default();
        assert_eq!(settings.soft_turn_limit, 25);
        assert_eq!(settings.hard_turn_limit, 35);
        assert_eq!(settings.run_timeout_secs, 600);
        assert_eq!(settings.consecutive_tool_fail_limit, 3);
        assert_eq!(settings.shell_timeout_secs, 60);
        assert_eq!(settings.shell_timeout_max_secs, 600);
    }

    #[test]
    fn completion_plans_cover_soft_hard_and_no_double_close() {
        let mut state = BrakeState::new(BrakeSettings::default());
        for _ in 1..DEFAULT_SOFT_TURN_LIMIT {
            assert_eq!(state.on_completion_call(), CompletionPlan::Continue);
        }
        assert_eq!(state.on_completion_call(), CompletionPlan::SoftHint);
        for _ in (DEFAULT_SOFT_TURN_LIMIT + 1)..DEFAULT_HARD_TURN_LIMIT {
            assert_eq!(state.on_completion_call(), CompletionPlan::Continue);
        }
        assert_eq!(
            state.on_completion_call(),
            CompletionPlan::ForceClose(BrakeReason::HardTurnLimit)
        );
        assert_eq!(state.on_completion_call(), CompletionPlan::AlreadyForced);
    }

    #[test]
    fn timeout_forces_close() {
        let mut state = BrakeState::new(BrakeSettings::default());
        state.started_at = Instant::now() - Duration::from_secs(DEFAULT_RUN_TIMEOUT_SECS + 1);
        assert_eq!(
            state.on_completion_call(),
            CompletionPlan::ForceClose(BrakeReason::RunTimeout)
        );
    }

    #[test]
    fn consecutive_failures_trip_and_success_resets() {
        let mut state = BrakeState::new(BrakeSettings::default());
        state.on_tool_outcome(true);
        state.on_tool_outcome(true);
        assert_eq!(state.forced_reason, None);
        state.on_tool_outcome(false);
        assert_eq!(state.consecutive_tool_failures, 0);
        state.on_tool_outcome(true);
        state.on_tool_outcome(true);
        state.on_tool_outcome(true);
        assert_eq!(
            state.forced_reason,
            Some(BrakeReason::ConsecutiveToolFailures)
        );
    }

    #[test]
    fn close_texts_contain_brake_type_in_chinese() {
        assert!(close_fallback_text(BrakeReason::HardTurnLimit).contains("硬轮次上限"));
        assert!(close_fallback_text(BrakeReason::RunTimeout).contains("总耗时上限"));
        assert!(close_fallback_text(BrakeReason::ConsecutiveToolFailures).contains("连续工具失败"));
        assert!(force_close_context(BrakeReason::RunTimeout)
            .text
            .contains("总耗时上限"));
    }

    #[test]
    fn rig_max_turns_is_hard_plus_one() {
        let settings = BrakeSettings::default();
        assert_eq!(rig_max_turns(settings), settings.hard_turn_limit + 1);
        assert_ne!(rig_max_turns(settings), usize::MAX);
        assert_ne!(rig_max_turns(settings), 6);
    }

    #[test]
    fn invalid_limits_clamp_to_defaults() {
        let mut settings = BrakeSettings {
            soft_turn_limit: 40,
            hard_turn_limit: 35,
            run_timeout_secs: 0,
            consecutive_tool_fail_limit: 0,
            shell_timeout_secs: 80,
            shell_timeout_max_secs: 20,
        };
        settings.clamp();
        assert_eq!(settings, BrakeSettings::default());
    }
}
