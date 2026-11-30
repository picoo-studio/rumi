//! 采集一轮内的模型/工具耗时与 token 增长，超时后给答复附上事实说明。
//!
//! 3 分钟是期望，不是拦截线：到点不中断，照常给答复。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_agent::agent::{
    AgentHook, DispatchAction, DispatchEvent, HookContext, OutcomeAction, OutcomeEvent,
};
use rig_core::effect::EffectKind;

use crate::agent::local_model::ChatConfig;
use crate::agent::rig_hook::tool_action_name;

pub(crate) const DEFAULT_RUN_EXPECTED_SECS: u64 = 180;

pub(crate) fn expected_secs_from_config(config: &ChatConfig) -> u64 {
    if config.run_expected_secs == 0 {
        DEFAULT_RUN_EXPECTED_SECS
    } else {
        config.run_expected_secs
    }
}

#[derive(Clone)]
pub(crate) struct TurnStats {
    inner: Arc<Mutex<TurnStatsState>>,
}

struct TurnStatsState {
    started: Instant,
    pending: HashMap<u64, Pending>,
    model_calls: Vec<ModelCallStat>,
    tools: Vec<ToolStat>,
    compact_count: usize,
    compact_ms: u64,
}

struct Pending {
    started: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Completion,
    Tool { name: String },
}

#[derive(Clone)]
struct ModelCallStat {
    elapsed_ms: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Clone)]
struct ToolStat {
    name: String,
    elapsed_ms: u64,
}

impl TurnStats {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TurnStatsState {
                started: Instant::now(),
                pending: HashMap::new(),
                model_calls: Vec::new(),
                tools: Vec::new(),
                compact_count: 0,
                compact_ms: 0,
            })),
        }
    }

    pub(crate) fn hook(&self) -> TurnStatsHook {
        TurnStatsHook {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) fn record_compact(&self, elapsed_ms: u64) {
        let mut state = self.inner.lock().unwrap();
        state.compact_count = state.compact_count.saturating_add(1);
        state.compact_ms = state.compact_ms.saturating_add(elapsed_ms);
    }

    pub(crate) fn explanation(&self, expected_secs: u64) -> Option<String> {
        let state = self.inner.lock().unwrap();
        build_explanation(&state, expected_secs)
    }
}

pub(crate) struct TurnStatsHook {
    inner: Arc<Mutex<TurnStatsState>>,
}

impl AgentHook for TurnStatsHook {
    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let kind = match event.kind {
            EffectKind::Completion { .. } => PendingKind::Completion,
            EffectKind::ToolCall { name, .. } => PendingKind::Tool { name: name.clone() },
            _ => return DispatchAction::Proceed,
        };
        self.inner.lock().unwrap().pending.insert(
            event.id.as_u64(),
            Pending {
                started: Instant::now(),
                kind,
            },
        );
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let pending = self
            .inner
            .lock()
            .unwrap()
            .pending
            .remove(&event.id.as_u64());
        let elapsed_ms = pending
            .as_ref()
            .map(|pending| pending.started.elapsed().as_millis() as u64)
            .unwrap_or(0);
        match event.kind {
            EffectKind::Completion { .. } => {
                let (input_tokens, output_tokens) = event
                    .completion()
                    .map(|response| (response.usage.input_tokens, response.usage.output_tokens))
                    .unwrap_or((None, None));
                self.inner.lock().unwrap().model_calls.push(ModelCallStat {
                    elapsed_ms,
                    input_tokens,
                    output_tokens,
                });
            }
            EffectKind::ToolCall { name, .. } => {
                let name = pending
                    .and_then(|pending| match pending.kind {
                        PendingKind::Tool { name } => Some(name),
                        PendingKind::Completion => None,
                    })
                    .unwrap_or_else(|| name.clone());
                self.inner
                    .lock()
                    .unwrap()
                    .tools
                    .push(ToolStat { name, elapsed_ms });
            }
            _ => {}
        }
        OutcomeAction::Proceed
    }
}

fn build_explanation(state: &TurnStatsState, expected_secs: u64) -> Option<String> {
    if expected_secs == 0 {
        return None;
    }
    let elapsed = state.started.elapsed();
    if elapsed < Duration::from_secs(expected_secs) {
        return None;
    }
    let total = format_duration(elapsed);
    let expected = format_secs(expected_secs);
    let mut parts = Vec::new();

    if !state.model_calls.is_empty() {
        parts.push(format_model_calls(&state.model_calls));
    }
    if !state.tools.is_empty() {
        parts.push(format_tools(&state.tools));
    }
    if let Some(growth) = format_token_growth(&state.model_calls) {
        parts.push(growth);
    }
    if state.compact_count > 0 {
        parts.push(format!(
            "中途压缩 {} 次，用时 {}",
            state.compact_count,
            format_millis(state.compact_ms)
        ));
    }
    let mut note = format!("本轮耗时 {total}，超过期望 {expected}。");
    if !parts.is_empty() {
        note.push_str(&parts.join("；"));
        note.push('。');
    }
    Some(note)
}

fn format_model_calls(calls: &[ModelCallStat]) -> String {
    let count = calls.len();
    if count <= 5 {
        let secs: Vec<String> = calls
            .iter()
            .map(|call| rounded_secs(call.elapsed_ms).to_string())
            .collect();
        format!("模型调用 {count} 次，分别耗时 {} 秒", secs.join("、"))
    } else {
        let total: u64 = calls.iter().map(|call| call.elapsed_ms).sum();
        let longest = calls.iter().map(|call| call.elapsed_ms).max().unwrap_or(0);
        format!(
            "模型调用 {count} 次，合计 {}，最长 {}",
            format_millis(total),
            format_millis(longest)
        )
    }
}

fn format_tools(tools: &[ToolStat]) -> String {
    let mut grouped: Vec<(String, usize, u64)> = Vec::new();
    for tool in tools {
        let label = tool_action_name(&tool.name);
        if let Some(entry) = grouped.iter_mut().find(|(name, _, _)| *name == label) {
            entry.1 = entry.1.saturating_add(1);
            entry.2 = entry.2.saturating_add(tool.elapsed_ms);
        } else {
            grouped.push((label, 1, tool.elapsed_ms));
        }
    }
    grouped.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let details: Vec<String> = grouped
        .iter()
        .map(|(name, count, ms)| {
            if *count > 1 {
                format!("{name} {count} 次共 {}", format_millis(*ms))
            } else {
                format!("{name} 1 次 {}", format_millis(*ms))
            }
        })
        .collect();
    format!("工具调用 {} 次：{}", tools.len(), details.join("，"))
}

fn format_token_growth(calls: &[ModelCallStat]) -> Option<String> {
    let inputs: Vec<u64> = calls.iter().filter_map(|call| call.input_tokens).collect();
    let first = *inputs.first()?;
    let last = *inputs.last()?;
    if first == 0 && last == 0 {
        return None;
    }
    if first == last {
        Some(format!("上下文约 {} token", format_tokens(last)))
    } else {
        Some(format!(
            "上下文从约 {} 增至 {} token",
            format_tokens(first),
            format_tokens(last)
        ))
    }
}

fn format_duration(elapsed: Duration) -> String {
    format_secs(elapsed.as_secs())
}

fn format_secs(secs: u64) -> String {
    let minutes = secs / 60;
    let seconds = secs % 60;
    if minutes == 0 {
        format!("{seconds} 秒")
    } else if seconds == 0 {
        format!("{minutes} 分钟")
    } else {
        format!("{minutes} 分 {seconds} 秒")
    }
}

fn rounded_secs(ms: u64) -> u64 {
    (ms + 500) / 1000
}

fn format_millis(ms: u64) -> String {
    let secs = rounded_secs(ms);
    if secs == 0 && ms > 0 {
        format!("{ms} 毫秒")
    } else {
        format_secs(secs)
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 10_000 {
        let wan = tokens as f64 / 10_000.0;
        if wan >= 10.0 {
            format!("{} 万", wan.round() as u64)
        } else {
            let tenths = (wan * 10.0).round() / 10.0;
            if (tenths - tenths.round()).abs() < f64::EPSILON {
                format!("{} 万", tenths.round() as u64)
            } else {
                format!("{tenths:.1} 万")
            }
        }
    } else {
        format!("{tokens}")
    }
}

pub(crate) fn append_timeout_note(answer: String, stats: &TurnStats, expected_secs: u64) -> String {
    let Some(note) = stats.explanation(expected_secs) else {
        return answer;
    };
    if answer.contains(note.trim_end_matches('。')) {
        return answer;
    }
    if answer.is_empty() {
        note
    } else {
        format!("{answer}\n\n{note}")
    }
}
