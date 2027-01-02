//! Agent turn spawning, streaming events, and `CallId`-matched tool state updates.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rig_agent::agent::Agent;
use rig_core::message::{DocumentSourceKind, Image, ImageMediaType, Message, Text, UserContent};
use tokio::sync::mpsc;

use crate::turn::{self, AgentMsg};

use super::app::{Entry, TOKEN_HOLD_MS, TokenAnim, UiState};

pub(crate) use crate::turn::SteerQueue;

pub(super) fn spawn_turn(prompt: String, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let mut attached: Vec<PathBuf> = Vec::new();
    for (tag, path) in std::mem::take(&mut ui.pending_images) {
        if prompt.contains(tag.as_str()) && !attached.contains(&path) { attached.push(path); }
    }
    start_turn(prompt, attached, ui, agent, tx);
}

/// 插话续接：插话那一行用户消息在按回车时就进了对话流（app）。这里只起下一轮，不再补一行——
/// 否则同一句插话会出现两次，后面那轮还会再带一次发言名。
pub(super) fn continue_turn(prompt: String, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    begin_turn(prompt, Vec::new(), ui, agent, tx, false);
}

pub(super) fn start_turn(prompt: String, attached: Vec<PathBuf>, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    begin_turn(prompt, attached, ui, agent, tx, true);
}

/// 右侧面板开着时，把正在看的对象（文档路径 / 通知列表）拼到发给模型的消息尾注里；
/// 对话流 `ui.entries` 仍只保留用户原始输入，不污染屏幕显示。
fn attach_panel_context(prompt: String, ui: &UiState) -> String {
    let note = match &ui.panel.target {
        super::detail::Target::Closed => return prompt,
        super::detail::Target::Doc(path) => {
            format!("[TUI 状态] 右侧详情面板正在打开文档：{}", path.display())
        }
        super::detail::Target::Notices => {
            let mut text = format!("[TUI 状态] 右侧详情面板正在打开：通知列表（{} 条）", ui.notices.len());
            if !ui.notices.is_empty() {
                text.push('\n');
                for n in &ui.notices {
                    // 只附要点行（第一条全角冒号前那段），说明文字留在面板里，避免把上下文撑大。
                    let head = n.text.split_once('：').map_or(n.text.as_str(), |(h, _)| h);
                    text.push_str(&format!("- {head}\n"));
                }
                text.truncate(text.trim_end().len());
            }
            text
        }
        super::detail::Target::Jobs => {
            format!("[TUI 状态] 右侧详情面板正在打开：后台作业列表（{} 个运行中）", ui.jobs_running)
        }
    };
    if prompt.is_empty() { note } else { format!("{prompt}\n\n{note}") }
}

fn begin_turn(prompt: String, attached: Vec<PathBuf>, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>, push_user: bool) {
    if push_user { ui.entries.push(Entry::User { text: prompt.clone() }); }
    let model_prompt = attach_panel_context(prompt, ui);
    ui.streaming.clear(); ui.reset_reasoning(); ui.active_tool = None; ui.active_since = Some(Instant::now()); ui.scroll_from_bottom = 0; ui.running = true;
    if let Some(a) = &ui.approval { a.cancel(); }
    ui.pending_approval = None; ui.approval_reply = None;
    if let Some(u) = &ui.undo { u.begin_turn(); }

    let history = turn::seed(&ui.history);
    let (agent, tx) = (agent.clone(), tx.clone());
    ui.active_task = Some(tokio::spawn(async move {
        let user_msg: Message = if attached.is_empty() {
            model_prompt.into()
        } else {
            let mut parts = vec![UserContent::Text(Text::new(model_prompt))];
            for path in attached {
                if let Ok(bytes) = std::fs::read(&path) {
                    parts.push(UserContent::Image(Image {
                        data: DocumentSourceKind::Raw(bytes),
                        media_type: Some(ImageMediaType::PNG),
                        ..Default::default()
                    }));
                }
            }
            Message::User { content: parts }
        };
        turn::run(&agent, user_msg, history, &tx).await;
    }));
}

pub(super) fn apply_agent_msg(msg: AgentMsg, ui: &mut UiState) {
    match msg {
        AgentMsg::TextDelta(delta) => ui.streaming.push_str(&delta),
        AgentMsg::ReasoningDelta(delta) => {
            ui.reasoning.push_str(&delta);
            if ui.reasoning.len() > 4096 {
                let tail: String = ui.reasoning.chars().rev().take(1024).collect::<String>().chars().rev().collect();
                ui.reasoning = tail;
            }
        }
        AgentMsg::ReasoningSummary { seq, text } => {
            ui.reasoning_inflight = false;
            if seq == ui.reasoning_gen && ui.running && ui.active_tool.is_none() && ui.streaming.is_empty() && !text.is_empty() {
                ui.reasoning_summary = text;
            }
        }
        AgentMsg::ToolStart(call) => {
            ui.flush_streaming();
            ui.reset_reasoning();
            let name = call.function.name.to_string(); let hint = tool_arg_hint(&name, &call.function.arguments);
            ui.active_tool = Some(name.clone()); ui.active_since = Some(Instant::now());
            ui.entries.push(Entry::Tool { call_id: Some(call.id), name, hint, done: false, is_err: false });
        }
        AgentMsg::ToolDone(result) => {
            let name = result.name.to_string();
            let open_subs_before = ui.entries.iter().filter(|e| matches!(e, Entry::Tool { name: n, done: false, .. } if n == "subagent")).count();
            let matched = ui.entries.iter()
                .rposition(|e| matches!(e, Entry::Tool { call_id: Some(id), done: false, .. } if id == &result.call))
                .or_else(|| ui.entries.iter().rposition(|e| matches!(e, Entry::Tool { name: n, done: false, .. } if n == &name)));
            if let Some(Entry::Tool { done, is_err, .. }) = matched.and_then(|i| ui.entries.get_mut(i)) { *done = true; *is_err = result.is_error; }
            else { ui.entries.push(Entry::Tool { call_id: Some(result.call), name: name.clone(), hint: String::new(), done: true, is_err: result.is_error }); }
            ui.active_tool = ui.entries.iter().rev().find_map(|e| match e { Entry::Tool { name, done: false, .. } => Some(name.clone()), _ => None });
            ui.active_since = Some(Instant::now());
            if name == "subagent" && open_subs_before > 0 {
                let open_subs_after = ui.entries.iter().filter(|e| matches!(e, Entry::Tool { name: n, done: false, .. } if n == "subagent")).count();
                if open_subs_after == 0 {
                    let total_subs = ui.entries.iter().rev().take_while(|e| !matches!(e, Entry::User { .. })).filter(|e| matches!(e, Entry::Tool { name: n, .. } if n == "subagent")).count();
                    if total_subs >= 2 { ui.push_hint(format!("已完成 {total_subs} 个子代理")); }
                }
            }
        }
        AgentMsg::Retried => { ui.streaming.clear(); ui.reset_reasoning(); ui.active_tool = None; ui.active_since = Some(Instant::now()); }
        AgentMsg::SegmentFlush => { ui.flush_streaming(); ui.reset_reasoning(); ui.active_tool = None; ui.active_since = Some(Instant::now()); }
        AgentMsg::Finished { output, messages } => {
            ui.running = false; ui.active_task = None; ui.active_tool = None; ui.active_since = None; ui.streaming.clear(); ui.reset_reasoning(); ui.want_repaint = true;
            if let Some(a) = &ui.approval { a.cancel(); }
            if let Some(u) = &ui.undo { u.commit_turn(); }
            ui.pending_approval = None;
            if !output.is_empty() { ui.entries.push(Entry::Assistant { text: output }); }
            ui.history.extend(messages); ui.save_history();
            let ctx = ui.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens;
            if ctx >= super::view::CONTEXT_WARN_TOKENS && !ui.compact_warned {
                ui.compact_warned = true;
                ui.push_hint(format!("上下文已达 {}K，可用 /compact 压缩", ctx / 1000));
            }
        }
        AgentMsg::Failed(err) => {
            ui.running = false; ui.active_task = None; ui.active_tool = None; ui.active_since = None; ui.reset_reasoning(); ui.flush_streaming(); ui.want_repaint = true;
            if let Some(a) = &ui.approval { a.cancel(); }
            if let Some(u) = &ui.undo { u.commit_turn(); }
            ui.pending_approval = None;
            ui.entries.push(Entry::Error { text: err }); ui.save_history();
        }
        AgentMsg::BrowserOpenFailed(err) => ui.push_hint(format!("无法打开浏览器：{err}")),
        AgentMsg::UpdateAvailable(has) => ui.update_available = has,
        AgentMsg::UpdateDone(result) => {
            ui.update_running = false;
            match result {
                // 点版本号触发的那次：装完就直接重启（重启后新 sha 一上去，底条提示自己就消了）。
                Ok(msg) => {
                    ui.push_hint(msg);
                    ui.update_available = false;
                    if ui.restart_after_update { ui.restart_after_update = false; ui.want_restart = true; ui.should_quit = true; }
                }
                Err(err) => ui.push_error(err),
            }
        }
        AgentMsg::CompactDone(result) => {
            ui.compact_running = false;
            match result {
                Ok(c) => {
                    ui.compact_warned = false;
                    // 底栏：压完一瞬间落到压缩后的大小（本地粗估 + 固定开销，不再缓动），落位后亮一拍再回 dim。
                    let now = Instant::now();
                    { let mut s = ui.stats.lock().unwrap_or_else(|e| e.into_inner()); s.context_tokens = c.context_tokens; }
                    ui.token_anim = Some(TokenAnim { from: c.context_tokens, to: c.context_tokens, started: now });
                    ui.token_glow_until = Some(now + Duration::from_millis(TOKEN_HOLD_MS));
                    ui.history = c.history;
                    ui.entries = vec![
                        Entry::System { text: format!("上下文已压缩：较早的 {} 条消息 → 摘要，保留最近 {} 条原文{}", c.old_count, c.kept_count, if c.archived.is_some() { "，旧历史已存档" } else { "" }) },
                        Entry::Assistant { text: c.summary },
                    ];
                    ui.transcript_cache.clear(); ui.scroll_from_bottom = 0;
                    ui.save_history();
                    ui.push_hint("上下文已压缩");
                }
                Err(err) => ui.push_error(err),
            }
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max { trimmed.to_string() }
    else { format!("{}…", trimmed.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

fn tool_arg_hint(name: &str, value: &rig_core::serde_json::Map<String, rig_core::serde_json::Value>) -> String {
    let get = |k| value.get(k).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    match name {
        "read" | "write" | "edit" | "delete" | "list" => get("path").map(|p| {
            let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() <= 2 { truncate_chars(p, 48) }
            else { truncate_chars(&format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]), 48) }
        }).unwrap_or_default(),
        "search" => get("pattern").map(|p| truncate_chars(p, 48)).unwrap_or_default(),
        "subagent" => get("task").map(|t| truncate_chars(t, 42)).unwrap_or_default(),
        "web_search" => get("query").map(|q| truncate_chars(q, 42)).unwrap_or_default(),
        "web_fetch" => get("url").map(|u| truncate_chars(u, 48)).unwrap_or_default(),
        "job_output" | "job_kill" => get("id").map(|id| id.to_string()).unwrap_or_default(),
        "shell" => get("command").map(|c| {
            let t = c.trim_start();
            let rest = t.strip_prefix("set -euo pipefail;").or_else(|| t.strip_prefix("set -e;")).or_else(|| t.strip_prefix("set -e\n")).unwrap_or(t);
            rest.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
        }).unwrap_or_default(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{CallId, ToolCall, ToolFunction, ToolName, ToolResult};
    use rig_core::serde_json::Map;

    #[test]
    fn tool_done_matches_by_call_id_out_of_order() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.running = true;
        let call = |id: &str| ToolCall {
            id: CallId::from_wire(id),
            function: ToolFunction { name: ToolName::new("read").unwrap(), arguments: Map::new(), invalid_arguments: None },
            native: None,
        };
        let res = |id: &str, is_error| ToolResult {
            call: CallId::from_wire(id), name: ToolName::new("read").unwrap(), content: Vec::new(), is_error,
        };
        apply_agent_msg(AgentMsg::ToolStart(call("c1")), &mut ui);
        apply_agent_msg(AgentMsg::ToolStart(call("c2")), &mut ui);
        apply_agent_msg(AgentMsg::ToolDone(res("c1", true)), &mut ui);
        assert!(matches!(&ui.entries[0], Entry::Tool { done: true, is_err: true, .. }));
        assert!(matches!(&ui.entries[1], Entry::Tool { done: false, is_err: false, .. }));
        assert_eq!(ui.active_tool.as_deref(), Some("read"));
        apply_agent_msg(AgentMsg::ToolDone(res("c2", false)), &mut ui);
        assert!(ui.active_tool.is_none());
    }

    #[test]
    fn attach_panel_context_includes_open_doc_or_notices_only_when_open() {
        use super::super::detail::Target;
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/tmp".into());
        assert_eq!(attach_panel_context("你好".into(), &ui), "你好", "面板关闭时原样返回");
        ui.panel.switch(Target::Doc("/tmp/demo.md".into()));
        let with_doc = attach_panel_context("改一下这篇".into(), &ui);
        assert!(with_doc.starts_with("改一下这篇\n\n"));
        assert!(with_doc.contains("[TUI 状态] 右侧详情面板正在打开文档：/tmp/demo.md"), "{with_doc}");
        ui.panel.switch(Target::Notices);
        ui.notices.push(crate::notify::Notice { from: "goal".into(), text: "#7 进行中 · 13/256 轮 · 知识内化：已交回（无高优候选）".into(), md: None });
        let with_notices = attach_panel_context("看下通知".into(), &ui);
        assert!(with_notices.contains("[TUI 状态] 右侧详情面板正在打开：通知列表（1 条）"), "{with_notices}");
        assert!(with_notices.trim_end().ends_with("- #7 进行中 · 13/256 轮 · 知识内化"), "通知要点行只附冒号前那段：{with_notices}");
        assert!(ui.panel.dirty_repaint, "切换右侧面板目标要触发无闪全量重画");
        ui.panel.dirty_repaint = false;
        ui.panel.close();
        assert!(ui.panel.dirty_repaint, "关闭右侧面板要触发无闪全量重画");
        ui.want_repaint = false;
        apply_agent_msg(AgentMsg::Finished { output: "完".into(), messages: Vec::new() }, &mut ui);
        assert!(ui.want_repaint, "轮末 Finished 要触发无闪全量重画");
    }
}
