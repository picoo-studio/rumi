//! 任务线重复失败保护。
//!
//! 只读结构化信号：工具名、规范化后的参数键、错误类别、重复/僵持次数。
//! 不读提示词或工具输出正文做关键词匹配；达到阈值后通过既有
//! `OutcomeAction::stop` / `CompletionCallAction::Stop` 交给 rig_loop 的
//! 现有 `Ev::Replace` 收口路径，不设硬轮次上限，也不新增任务状态。

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, OutcomeAction, OutcomeEvent,
};
use rig_agent::completion::PromptError;
use rig_core::effect::{Answered, EffectKind};
use rig_core::error::ErrorKind;
use rig_core::message::AssistantContent;
use rig_core::tool::ToolResult;

/// 触发收口时交给 rig_loop 的停止原因（机器标记，不是自然语言）。
pub(crate) const REPEAT_FAILURE_STOP: &str = "rumi-task-repeat-failure";
/// 同一调用 / 同一错误类别连续失败阈值。
pub(crate) const FAILURE_LIMIT: usize = 3;
/// 连续无新结果（每轮都有工具调用但没有新成功输出）的轮数阈值。
pub(crate) const NO_PROGRESS_TURNS: usize = 3;

const SUMMARY_MAX_CHARS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BrakeReason {
    /// 同一工具名 + 同一参数 + 同一错误类别连续失败。
    RepeatedCall {
        tool: String,
        error_kind: String,
        count: usize,
    },
    /// 同一错误类别连续失败（工具或参数可能不同）。
    RepeatedErrorKind { error_kind: String, count: usize },
    /// 连续多轮工具调用都没有产生新的成功结果。
    NoProgress { turns: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrakeRecord {
    pub(crate) reason: BrakeReason,
    pub(crate) last_summary: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct RepeatFailureState {
    record: Option<BrakeRecord>,
}

impl RepeatFailureState {
    pub(crate) fn record(&self) -> Option<&BrakeRecord> {
        self.record.as_ref()
    }
}

#[derive(Default)]
struct TurnProgress {
    had_tools: bool,
    new_result: bool,
}

#[derive(Default)]
struct Tracker {
    last_call: Option<(String, String, String)>,
    consecutive_call: usize,
    last_category: Option<String>,
    consecutive_category: usize,
    /// 每个（工具名，参数键）上一次成功输出的结构摘要，用于判断是否新结果。
    last_success: HashMap<(String, String), u64>,
    turns: HashMap<usize, TurnProgress>,
    stale_turns: usize,
    last_summary: Option<String>,
}

pub(crate) struct RepeatFailureHook {
    state: Arc<Mutex<RepeatFailureState>>,
    tracker: Mutex<Tracker>,
}

impl RepeatFailureHook {
    pub(crate) fn new(state: Arc<Mutex<RepeatFailureState>>) -> Self {
        Self {
            state,
            tracker: Mutex::new(Tracker::default()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RepeatFailureState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_tracker(&self) -> std::sync::MutexGuard<'_, Tracker> {
        self.tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn brake(&self, tracker: &Tracker, reason: BrakeReason) -> OutcomeAction {
        let mut state = self.lock_state();
        if state.record.is_none() {
            state.record = Some(BrakeRecord {
                reason,
                last_summary: tracker.last_summary.clone(),
            });
        }
        OutcomeAction::stop(REPEAT_FAILURE_STOP)
    }
}

impl AgentHook for RepeatFailureHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        if self.no_progress_at_call(event.turn) {
            CompletionCallAction::Stop(REPEAT_FAILURE_STOP.into())
        } else {
            CompletionCallAction::Continue
        }
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        match event.kind {
            EffectKind::Completion { .. } => {
                if let Some(response) = event.completion() {
                    if let Some(summary) = completion_summary(&response.choice) {
                        self.lock_tracker().last_summary = Some(summary);
                    }
                }
                OutcomeAction::proceed()
            }
            EffectKind::ToolCall { name, args } => self.on_tool_outcome(name, args, &event),
            _ => OutcomeAction::proceed(),
        }
    }
}

impl RepeatFailureHook {
    fn no_progress_at_call(&self, turn: usize) -> bool {
        let mut tracker = self.lock_tracker();
        if turn <= 1 {
            return false;
        }
        let Some(progress) = tracker.turns.remove(&(turn - 1)) else {
            return false;
        };
        if !progress.had_tools {
            return false;
        }
        if progress.new_result {
            tracker.stale_turns = 0;
            return false;
        }
        tracker.stale_turns += 1;
        if tracker.stale_turns < NO_PROGRESS_TURNS {
            return false;
        }
        let reason = BrakeReason::NoProgress {
            turns: tracker.stale_turns,
        };
        let mut state = self.lock_state();
        if state.record.is_none() {
            state.record = Some(BrakeRecord {
                reason,
                last_summary: tracker.last_summary.clone(),
            });
        }
        true
    }

    fn on_tool_outcome(&self, name: &str, args: &str, event: &OutcomeEvent<'_>) -> OutcomeAction {
        let mut tracker = self.lock_tracker();
        let category = failure_category(event);
        let args_key = canonical_args(args);
        let turn = event.turn;

        let Some(category) = category else {
            // 成功结果：清空连续失败计数，并按输出摘要判断有没有新结果。
            tracker.last_call = None;
            tracker.consecutive_call = 0;
            tracker.last_category = None;
            tracker.consecutive_category = 0;

            let digest = success_digest(event);
            let key = (name.to_string(), args_key);
            let is_new = tracker.last_success.insert(key, digest) != Some(digest);
            let progress = tracker.turns.entry(turn).or_default();
            progress.had_tools = true;
            progress.new_result |= is_new;
            return OutcomeAction::proceed();
        };

        tracker.turns.entry(turn).or_default().had_tools = true;

        let call_key = (name.to_string(), args_key, category.clone());
        if tracker.last_call.as_ref() == Some(&call_key) {
            tracker.consecutive_call += 1;
        } else {
            tracker.last_call = Some(call_key);
            tracker.consecutive_call = 1;
        }
        if tracker.last_category.as_deref() == Some(category.as_str()) {
            tracker.consecutive_category += 1;
        } else {
            tracker.last_category = Some(category.clone());
            tracker.consecutive_category = 1;
        }

        if tracker.consecutive_call >= FAILURE_LIMIT {
            let reason = BrakeReason::RepeatedCall {
                tool: name.to_string(),
                error_kind: category,
                count: tracker.consecutive_call,
            };
            return self.brake(&tracker, reason);
        }
        if tracker.consecutive_category >= FAILURE_LIMIT {
            let reason = BrakeReason::RepeatedErrorKind {
                error_kind: category,
                count: tracker.consecutive_category,
            };
            return self.brake(&tracker, reason);
        }
        OutcomeAction::proceed()
    }
}

/// 结构化失败类别：工具结果的错误/拒绝/跳过类型，或 effect 的错误分类。
fn failure_category(event: &OutcomeEvent<'_>) -> Option<String> {
    if let Some(result) = event.tool_result() {
        if let Some(error) = result.error() {
            return Some(error.kind().as_str().to_string());
        }
        if result.is_refused() {
            return Some("denied".into());
        }
        if result.is_skipped() {
            return Some("skipped".into());
        }
        return None;
    }
    if let Err(report) = event.outcome {
        return Some(match report.kind {
            ErrorKind::Tool(kind) => kind.as_str().to_string(),
            other => other.code().to_string(),
        });
    }
    match event.outcome {
        Ok(Answered::ToolResult { result }) => match result.status_name() {
            "success" => None,
            status => Some(status.to_string()),
        },
        _ => None,
    }
}

fn success_digest(event: &OutcomeEvent<'_>) -> u64 {
    let rendered = event
        .tool_result()
        .map(ToolResult::output)
        .map(|output| output.render())
        .unwrap_or_default();
    let mut hasher = DefaultHasher::new();
    rendered.hash(&mut hasher);
    hasher.finish()
}

fn canonical_args(args: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(value) => canonical_json(&value),
        Err(_) => args.trim().to_string(),
    }
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(key.clone()),
                        canonical_json(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        serde_json::Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

fn completion_summary(choice: &[AssistantContent]) -> Option<String> {
    let mut text = String::new();
    for block in choice {
        if let AssistantContent::Text(part) = block {
            let part = part.text.trim();
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    if text.is_empty() {
        return None;
    }
    Some(clip(&text, SUMMARY_MAX_CHARS))
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max_chars).collect();
    clipped.push('…');
    clipped
}

/// 从刹车停止原因还原收口文本；非本保护的取消返回 `None`。
pub(crate) fn receipt(
    error: &PromptError,
    state: &Arc<Mutex<RepeatFailureState>>,
) -> Option<String> {
    let PromptError::Cancelled { reason, .. } = error else {
        return None;
    };
    if reason != REPEAT_FAILURE_STOP {
        return None;
    }
    let state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.record().cloned().map(|record| wrap_up_text(&record))
}

/// 把结构化刹车记录整理成交给现有 `Ev::Replace` 的收口文本。
pub(crate) fn wrap_up_text(record: &BrakeRecord) -> String {
    let summary = record
        .last_summary
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("（尚无文本结论，沿用卡内已有上下文）");
    let missing = match &record.reason {
        BrakeReason::RepeatedCall {
            tool,
            error_kind,
            count,
        } => format!(
            "工具 `{tool}` 以相同参数连续失败 {count} 次（错误类别 `{error_kind}`），已停止重试。"
        ),
        BrakeReason::RepeatedErrorKind { error_kind, count } => {
            format!("工具调用连续失败 {count} 次（错误类别 `{error_kind}`），已停止重试。")
        }
        BrakeReason::NoProgress { turns } => {
            format!("连续 {turns} 轮工具调用都没有产生新结果，已停止重试。")
        }
    };
    format!(
        "已有结论：{summary}\n\
         缺什么/阻塞项：{missing}\n\
         换哪条通道：改用其他工具或执行器继续；确实无法推进时走现有阻塞出口（not_executed / owner_decision）交回。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::effect::EffectId;
    use rig_core::error::ErrorReport;
    use rig_core::message::CallId;
    use rig_core::tool::{ToolExecutionError, ToolOutput};

    fn call_id() -> &'static CallId {
        static CALL: std::sync::OnceLock<CallId> = std::sync::OnceLock::new();
        CALL.get_or_init(|| CallId::from_wire("tc1"))
    }

    fn outcome<'a>(
        kind: &'a EffectKind,
        outcome: &'a Result<Answered, ErrorReport>,
        turn: usize,
    ) -> OutcomeEvent<'a> {
        OutcomeEvent {
            id: EffectId::from_raw(1),
            kind,
            outcome,
            turn,
            call_id: Some(call_id()),
            context: None,
        }
    }

    fn timeout_result() -> Result<Answered, ErrorReport> {
        Ok(Answered::ToolResult {
            result: ToolResult::failed(ToolExecutionError::new(
                rig_core::tool::ToolErrorKind::Timeout,
                "fixture timeout after 30s",
            )),
        })
    }

    fn success_result(text: &str) -> Result<Answered, ErrorReport> {
        Ok(Answered::ToolResult {
            result: ToolResult::success(ToolOutput::text(text)),
        })
    }

    fn is_stop(action: &OutcomeAction) -> bool {
        matches!(
            action,
            OutcomeAction::Replace(Err(report))
                if report.kind == ErrorKind::Cancelled && report.message == REPEAT_FAILURE_STOP
        )
    }

    fn hook() -> (RepeatFailureHook, Arc<Mutex<RepeatFailureState>>) {
        let state = Arc::new(Mutex::new(RepeatFailureState::default()));
        (RepeatFailureHook::new(Arc::clone(&state)), state)
    }

    #[test]
    fn stops_after_three_identical_timeouts_and_wraps_up() {
        let (hook, state) = hook();
        let kind = EffectKind::ToolCall {
            name: "mcp_aide_send".into(),
            args: r#"{"target":"dev","text":"ping"}"#.into(),
        };
        let timed_out = timeout_result();

        for turn in 1..=2 {
            let action = hook.on_tool_outcome(
                "mcp_aide_send",
                r#"{"target":"dev","text":"ping"}"#,
                &outcome(&kind, &timed_out, turn),
            );
            assert!(matches!(action, OutcomeAction::Proceed));
        }
        let action = hook.on_tool_outcome(
            "mcp_aide_send",
            r#"{"target":"dev","text":"ping"}"#,
            &outcome(&kind, &timed_out, 3),
        );
        assert!(is_stop(&action));

        let record = state
            .lock()
            .unwrap()
            .record()
            .cloned()
            .expect("brake record");
        assert_eq!(
            record.reason,
            BrakeReason::RepeatedCall {
                tool: "mcp_aide_send".into(),
                error_kind: "timeout".into(),
                count: 3,
            }
        );
        let text = wrap_up_text(&record);
        assert!(text.contains("已有结论："), "{text}");
        assert!(text.contains("缺什么/阻塞项："), "{text}");
        assert!(text.contains("换哪条通道："), "{text}");
        assert!(text.contains("mcp_aide_send"), "{text}");
        assert!(text.contains("timeout"), "{text}");
        assert!(text.contains("3 次"), "{text}");

        let error = PromptError::cancelled(Vec::new(), REPEAT_FAILURE_STOP);
        let receipt_text = receipt(&error, &state).expect("repeat failure receipt");
        assert_eq!(receipt_text, text);
        let unrelated = PromptError::cancelled(Vec::new(), "other-stop");
        assert!(receipt(&unrelated, &state).is_none());
    }

    #[test]
    fn same_error_kind_across_different_args_still_brakes_after_three() {
        let (hook, state) = hook();
        let kind_a = EffectKind::ToolCall {
            name: "mcp_aide_send".into(),
            args: r#"{"target":"a"}"#.into(),
        };
        let kind_b = EffectKind::ToolCall {
            name: "mcp_aide_send".into(),
            args: r#"{"target":"b"}"#.into(),
        };
        let timed_out = timeout_result();
        assert!(matches!(
            hook.on_tool_outcome(
                "mcp_aide_send",
                r#"{"target":"a"}"#,
                &outcome(&kind_a, &timed_out, 1)
            ),
            OutcomeAction::Proceed
        ));
        assert!(matches!(
            hook.on_tool_outcome(
                "mcp_aide_send",
                r#"{"target":"b"}"#,
                &outcome(&kind_b, &timed_out, 2)
            ),
            OutcomeAction::Proceed
        ));
        let action = hook.on_tool_outcome(
            "mcp_aide_send",
            r#"{"target":"a"}"#,
            &outcome(&kind_a, &timed_out, 3),
        );
        assert!(is_stop(&action));
        let record = state
            .lock()
            .unwrap()
            .record()
            .cloned()
            .expect("brake record");
        assert_eq!(
            record.reason,
            BrakeReason::RepeatedErrorKind {
                error_kind: "timeout".into(),
                count: 3,
            }
        );
    }

    #[test]
    fn success_resets_failure_streak_and_new_results_keep_long_task_running() {
        let (hook, state) = hook();
        let kind = EffectKind::ToolCall {
            name: "mcp_aide_send".into(),
            args: r#"{"target":"dev"}"#.into(),
        };
        let failed = timeout_result();
        let progressed = success_result("step 1");
        let args = r#"{"target":"dev"}"#;
        assert!(matches!(
            hook.on_tool_outcome("mcp_aide_send", args, &outcome(&kind, &failed, 1)),
            OutcomeAction::Proceed
        ));
        assert!(matches!(
            hook.on_tool_outcome("mcp_aide_send", args, &outcome(&kind, &failed, 2)),
            OutcomeAction::Proceed
        ));
        assert!(matches!(
            hook.on_tool_outcome("mcp_aide_send", args, &outcome(&kind, &progressed, 3)),
            OutcomeAction::Proceed
        ));
        assert!(matches!(
            hook.on_tool_outcome("mcp_aide_send", args, &outcome(&kind, &failed, 4)),
            OutcomeAction::Proceed
        ));
        assert!(state.lock().unwrap().record().is_none());

        // 三轮都有新成功结果：下一轮模型调用不应触发僵持收口。
        for turn in 5..=7 {
            let ok = success_result(&format!("step {turn}"));
            assert!(matches!(
                hook.on_tool_outcome("mcp_aide_send", args, &outcome(&kind, &ok, turn)),
                OutcomeAction::Proceed
            ));
        }
        for next_turn in 6..=8 {
            assert!(!hook.no_progress_at_call(next_turn));
        }
        assert!(state.lock().unwrap().record().is_none());
    }

    #[test]
    fn three_stale_turns_stop_before_next_model_call() {
        let (hook, state) = hook();
        let kind = EffectKind::ToolCall {
            name: "mcp_search".into(),
            args: r#"{"pattern":"x"}"#.into(),
        };
        let same = success_result("same output");

        // 第 1 轮拿到首个成功结果算有进展；之后连续 3 轮同样输出不再算新结果。
        for turn in 1..=4 {
            assert!(matches!(
                hook.on_tool_outcome(
                    "mcp_search",
                    r#"{"pattern":"x"}"#,
                    &outcome(&kind, &same, turn)
                ),
                OutcomeAction::Proceed
            ));
        }
        for next_turn in 2..=5 {
            let stops = hook.no_progress_at_call(next_turn);
            if next_turn < 5 {
                assert!(!stops, "turn {next_turn}");
            } else {
                assert!(stops, "turn {next_turn}");
            }
        }
        let record = state
            .lock()
            .unwrap()
            .record()
            .cloned()
            .expect("brake record");
        assert_eq!(record.reason, BrakeReason::NoProgress { turns: 3 });
    }
}
