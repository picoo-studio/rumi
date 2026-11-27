use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use unicode_width::UnicodeWidthChar;

use crate::agent::local_model::{
    chat_completion_with_http, clip_reason, extract_failure_reason, probe_public_ip, ChatConfig,
    GatewayHttpError, HttpErrorKind, HttpRecord, ModelError, GATEWAY_REASON_HUB_CHARS,
    GATEWAY_REASON_USER_CHARS, UNKNOWN_PUBLIC_IP,
};
use rumi_core::protocol::{validate_images, Image, Line, Scope, STOPPED};

pub(crate) const STARTUP_FAILED: &str = "llm 未就绪，任务未发送：";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    /// Live indicator. The room shows this on the spinner, not as a chat line.
    #[allow(dead_code)]
    Status(String),
    Delta(String),
    Replace(String),
    /// 已确认还会继续工作的公开说明；不是草稿、推理或工具日志。
    Milestone(String),
    /// 固定词表的公开工具状态；不携带参数、输出或推理。
    Activity(String),
    /// Safe, structured summary of a completed tool call for task history.
    ToolEvent {
        action: String,
        target: String,
        result: String,
    },
    /// Structured tool lifecycle, separate from model-authored status text.
    Execution(rumi_core::protocol::ExecutionState),
    /// Hidden run log. Never a chat line, never sent to the room.
    Trace(String),
    Plan(crate::agent::tools::plan::PlanUpdate),
}

#[derive(Debug, Default)]
pub struct Acc {
    streamed: String,
    answer: String,
    plain: String,
    status: String,
    pending_note: Option<String>,
    err: Option<String>,
    /// 这一轮有工具被权限名单拒绝。有字时任务以这句中文失败。
    denied: Option<String>,
    saw_json: bool,
    tools: HashMap<String, ToolRun>,
    saw_tools: bool,
    changes: Vec<String>,
    checks: Vec<String>,
    report_root: Option<PathBuf>,
}

#[derive(Debug)]
struct ToolRun {
    label: &'static str,
    name: Option<String>,
    keyword: Option<String>,
    path: Option<String>,
    check: Option<&'static str>,
    started: Option<Instant>,
}

#[derive(Clone, Copy)]
struct TurnBudget {
    request: Duration,
    model: Duration,
    tool: Duration,
}

impl Default for TurnBudget {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(20),
            model: Duration::from_secs(86_400),
            tool: Duration::from_secs(86_400),
        }
    }
}

struct TurnClock {
    started: Instant,
    session_started: Instant,
    phase_started: Instant,
    setup: Option<Duration>,
    model: Duration,
    tool: Duration,
    active: HashMap<String, (Instant, String)>,
    first_tool_result: Option<Duration>,
    first_text: Option<Duration>,
    model_name: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    model_calls: usize,
    tool_calls: usize,
}

impl TurnClock {
    fn new(started: Instant) -> Self {
        let now = Instant::now();
        Self {
            started,
            session_started: now,
            phase_started: now,
            setup: None,
            model: Duration::ZERO,
            tool: Duration::ZERO,
            active: HashMap::new(),
            first_tool_result: None,
            first_text: None,
            model_name: None,
            input_tokens: None,
            cache_read_tokens: None,
            model_calls: 0,
            tool_calls: 0,
        }
    }

    fn begin(&mut self) {
        self.phase_started = Instant::now();
        self.setup = Some(self.phase_started - self.session_started);
    }

    fn observe(&mut self, event: &Value) {
        let now = Instant::now();
        let was_model = self.active.is_empty();
        let data = event.get("data");
        if event["type"] == "session.start" {
            self.model_name = data
                .and_then(|data| data["selectedModel"].as_str())
                .map(str::to_string);
        }
        if event["type"] == "assistant.usage" {
            self.model_calls += 1;
            if let Some(data) = data {
                if let Some(model) = data["model"].as_str() {
                    self.model_name = Some(model.to_string());
                }
                if let Some(tokens) = data["inputTokens"].as_u64() {
                    self.input_tokens = Some(self.input_tokens.unwrap_or(0) + tokens);
                }
                if let Some(tokens) = data["cacheReadTokens"].as_u64() {
                    self.cache_read_tokens = Some(self.cache_read_tokens.unwrap_or(0) + tokens);
                }
            }
        }
        let content = match event["type"].as_str() {
            Some("assistant.message_delta") => data.and_then(|data| data["deltaContent"].as_str()),
            Some("assistant.message") => data.and_then(|data| data["content"].as_str()),
            _ => None,
        };
        if content.is_some_and(|text| !crate::agent::job_loop::public_text(text).trim().is_empty())
        {
            self.first_text.get_or_insert(now - self.started);
        }
        let id = str_field(data, "toolCallId");
        match event.get("type").and_then(Value::as_str) {
            Some("tool.execution_start" | "external_tool.requested") => {
                if !self.active.contains_key(&id) {
                    self.tool_calls += 1;
                    self.active.insert(id, (now, tool_wait_name(data)));
                }
            }
            Some("tool.execution_complete") => {
                let completed = self.active.remove(&id).map(|_| now - self.started);
                self.first_tool_result = self.first_tool_result.or(completed);
            }
            _ => {}
        }
        if self.setup.is_some() && was_model != self.active.is_empty() {
            if was_model {
                self.model += now - self.phase_started;
            } else {
                self.tool += now - self.phase_started;
            }
            self.phase_started = now;
        }
    }

    fn deadline(&self, budget: TurnBudget) -> (Instant, &'static str, Duration) {
        match self.active.values().min_by_key(|(started, _)| *started) {
            Some((started, _)) => (*started + budget.tool, "工具等待", budget.tool),
            None => (self.phase_started + budget.model, "模型等待", budget.model),
        }
    }

    fn status(&self) -> String {
        match self.active.values().min_by_key(|(started, _)| *started) {
            Some((started, label)) => {
                let name = label.trim();
                if name.ends_with("rumi_aide send") {
                    return "正在发送 AIDE 消息（rumi_aide）".into();
                }
                let elapsed = started.elapsed().as_secs();
                if name.is_empty() {
                    format!("工具 {}s", elapsed)
                } else {
                    format!("{name} {elapsed}s")
                }
            }
            None => "正在等模型（inflight）".into(),
        }
    }

    fn execution(&self) -> rumi_core::protocol::ExecutionState {
        match self.active.values().min_by_key(|(started, _)| *started) {
            Some((started, tool)) => rumi_core::protocol::ExecutionState::ToolWait {
                tool: tool.clone(),
                started_ms: rumi_core::protocol::now_ms()
                    .saturating_sub(started.elapsed().as_millis() as u64),
            },
            None => rumi_core::protocol::ExecutionState::Running,
        }
    }

    fn report(&self) -> Value {
        let now = Instant::now();
        let elapsed = now - self.phase_started;
        let running = self.setup.is_some();
        json!({
            "total_ms": (now - self.started).as_millis(),
            "preflight_ms": (self.session_started - self.started).as_millis(),
            "setup_ms": self.setup.unwrap_or(now - self.session_started).as_millis(),
            "model_wait_ms": (self.model + if running && self.active.is_empty() { elapsed } else { Duration::ZERO }).as_millis(),
            "tool_wait_ms": (self.tool + if running && !self.active.is_empty() { elapsed } else { Duration::ZERO }).as_millis(),
            "first_tool_result_ms": self.first_tool_result.map(|duration| duration.as_millis()),
            "first_text_ms": self.first_text.map(|duration| duration.as_millis()),
            "model": self.model_name,
            "input_tokens": self.input_tokens,
            "cache_read_tokens": self.cache_read_tokens,
            "model_calls": self.model_calls,
            "tool_calls": self.tool_calls,
        })
    }
}

fn budget_error(stage: &str, budget: Duration, changes: &[String]) -> String {
    let mut reason = format!(
        "运行期{stage}超时（{}秒）。本轮已停止等待；工具是否完成须核对已有证据，不得自动重放，需换路或明确卡点。",
        budget.as_secs_f64()
    );
    let evidence: Vec<_> = changes.iter().take(3).cloned().collect();
    if !evidence.is_empty() {
        reason.push_str(&format!("已确认工具结果：{}。", evidence.join("、")));
    }
    technical_error(&reason)
}

fn technical_error(reason: &str) -> String {
    format!(
        "{reason}\n{} {}",
        crate::agent::job_loop::MARK,
        json!({"decision":"continue", "kind":"task", "blocker_kind":"technical",
            "task":format!("先核对已执行工具的结果，再修复或更换工具桥/执行环境；不得盲目重放。真实错误：{reason}"),
            "reason":reason})
    )
}

pub struct Opts {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub prompt: String,
    pub images: Vec<Image>,
    /// Turn log stand-in for `prompt`. Set when the prompt carries a role file
    /// so the archive keeps the path and not the file body.
    pub prompt_log: Option<String>,
    pub kind: &'static str,
    pub allow_tools: bool,
    pub mcp_config: Option<String>,
    pub rec: Option<std::sync::Arc<crate::agent::archive::Rec>>,
    pub source_device: String,
    pub source_role: String,
    pub source_job_id: Option<String>,
    /// Checkpoint key (`room` or a sanitized DM pair). Empty skips history load.
    pub history_key: String,
    /// DM peer when history is a direct message; empty for the room.
    pub history_peer: String,
    pub asker: String,
    pub runner: String,
    pub gateway_diag: Option<Arc<Mutex<Option<rumi_core::protocol::GatewayDiag>>>>,
    pub tool_auth: Option<crate::agent::tool_auth::Runtime>,
}

/// One warm `llm --headless --stdio`. Chat and full stay on separate processes.
/// `--no-remote` was removed; passing it exits the process and closes stdout.
pub fn server_args(full: bool) -> Vec<String> {
    let mut args = vec![
        "--headless".into(),
        "--stdio".into(),
        "--no-auto-update".into(),
        "--model".into(),
        "auto".into(), // LLM 路由
        "--log-level".into(),
        "none".into(),
    ];
    if !full {
        args.extend([
            "--no-custom-instructions".into(),
            "--disable-builtin-mcps".into(),
        ]);
    }
    args
}

fn server_args_with_mcp(full: bool, mcp_path: Option<&Path>) -> Vec<String> {
    let mut args = server_args(full);
    if let Some(path) = mcp_path {
        args.extend([
            "--additional-mcp-config".into(),
            format!("@{}", path.display()),
        ]);
    }
    args
}

pub fn prompt_for(
    agent: &str,
    scope: Scope,
    asker: &str,
    text: &str,
    transcript: &[Line],
    allow_tools: bool,
    edit: bool,
) -> Result<String, String> {
    let identity = if edit {
        let mut id = crate::agent::prompt::section_from(agent, "PLAYBOOK").or_else(|_| {
            crate::agent::prompt::section_from(crate::agent::prompt::DEFAULT_AGENT, "PLAYBOOK")
        })?;
        id.push_str(&crate::agent::prompt::section_from(agent, "EDIT")?);
        id.push_str(&crate::agent::intent::brief(agent)?);
        id
    } else if allow_tools {
        crate::agent::prompt::section_from(agent, "ROOM_TOOLS")?
    } else {
        crate::agent::prompt::section_from(agent, "ROOM_ONLY")?
    };
    let card = classify_task_card(text, transcript);
    let mut identity = identity;
    if allow_tools {
        identity.push_str(crate::agent::prompt::TOOL_ACCESS_CONTRACT);
        if card == crate::agent::prompt::TaskCardKind::Aide {
            identity.push_str(crate::agent::prompt::AIDE_ACCESS_CONTRACT);
        }
    } else if !edit {
        identity.push_str(crate::agent::prompt::NO_TOOLS_CONTRACT);
    }
    let mut identity = identity + crate::agent::prompt::SAFETY_CONTRACT;
    if crate::agent::prompt::include_context_contract(card) {
        identity.push_str(&crate::agent::prompt::section_from(agent, "CONTEXT")?);
    }
    identity.push_str(&crate::agent::prompt::loop_contract_by_card(agent, card));
    identity.push_str(&crate::agent::prompt::progress_contract(agent));
    if allow_tools || edit {
        identity.push_str("提示分层：");
        identity.push_str(card.as_str());
        identity.push('\n');
    }
    let budget = TurnBudget::default();
    identity.push_str(&format!(
        "运行期预算：模型等待最多{}秒，单个工具等待最多{}秒；流式片段、心跳或重复进度不刷新预算。超时后核对已有结果并换路，工具副作用未知时不可直接重放。\n",
        budget.model.as_secs(), budget.tool.as_secs()
    ));
    if allow_tools || edit {
        identity.push_str(&crate::agent::prompt::execution_contract(agent));
        identity.push_str(&crate::agent::prompt::tool_efficiency(agent));
        identity.push_str("rumi_plan 只用于当前会话计划，不是持久记忆，也不是 /task。简单任务只填 goal+acceptance；多阶段才列步骤并随执行更新状态；不要另建重复的 SQL todos。每次只展开当前验收点。计划全部完成不等于整体任务已验收。\n");
    }
    let channel = if scope == Scope::Room {
        crate::agent::prompt::CHAN_ROOM
    } else {
        crate::agent::prompt::CHAN_DM
    };
    let extra = if edit {
        crate::agent::ledger::hint(text)
    } else {
        String::new()
    };
    let recent = recent_lines(transcript);
    Ok(crate::agent::prompt::assemble(
        &identity, channel, &recent, &extra, asker, text,
    ))
}

fn recent_lines(transcript: &[Line]) -> Vec<(&str, &str)> {
    transcript
        .iter()
        .map(|line| (line.from.as_str(), line.text.as_str()))
        .collect()
}

fn classify_task_card(text: &str, transcript: &[Line]) -> crate::agent::prompt::TaskCardKind {
    fn has(hay: &str, needle: &str) -> bool {
        hay.contains(needle)
    }
    if has(text, "【AIDE卡】")
        || transcript.iter().any(|line| {
            line.from == crate::agent::prompt::TASK_FROM && has(&line.text, "【AIDE卡】")
        })
    {
        return crate::agent::prompt::TaskCardKind::Aide;
    }
    if has(text, "【修复卡】")
        || has(text, "【代码修改卡】")
        || transcript.iter().any(|line| {
            line.from == crate::agent::prompt::TASK_FROM
                && (has(&line.text, "【修复卡】") || has(&line.text, "【代码修改卡】"))
        })
    {
        return crate::agent::prompt::TaskCardKind::Fix;
    }
    if has(text, "【收敛")
        || transcript
            .iter()
            .any(|line| line.from == crate::agent::prompt::TASK_FROM && has(&line.text, "【收敛"))
    {
        return crate::agent::prompt::TaskCardKind::Converge;
    }
    crate::agent::prompt::TaskCardKind::Generic
}

pub fn feed(acc: &mut Acc, line: &str, out: &mut Vec<Ev>) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        if !acc.saw_json {
            acc.plain.push_str(line);
            acc.plain.push('\n');
        }
        return;
    };
    acc.saw_json = true;
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let data = v.get("data");
    match kind {
        "rumi.plan" => match crate::agent::tools::plan::parse(data.unwrap_or(&Value::Null)) {
            Ok(update) => out.push(Ev::Plan(update)),
            Err(error) => crate::log_err_here(&error),
        },
        "assistant.turn_start"
        | "model.call_start"
        | "model.turn_started"
        | "model.model_call_started" => {
            // 清掉草稿；公开里程碑等后续工具事件确认。
            acc.streamed.clear();
            if !acc.answer.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            // 调用刚发出，发送结束还要时间。这段留在发送，别算进思考。关键行为留着。
            if generic_status(&acc.status) {
                push_status(acc, out, "正在发送中");
            }
        }
        "assistant.intent" => {
            let intent = str_field(data, "intent");
            if let Some(line) = public_act(&intent) {
                push_status(acc, out, &line);
                out.push(Ev::Trace(line));
            }
        }
        "assistant.reasoning_delta" => {
            if acc.streamed.is_empty() && generic_status(&acc.status) {
                push_status(acc, out, "正在思考中");
            }
        }
        "assistant.reasoning" => {
            if acc.streamed.is_empty() && generic_status(&acc.status) {
                push_status(acc, out, "正在思考中");
            }
        }
        "tool.execution_start" => {
            flush_note(acc, out);
            if !acc.answer.is_empty() || !acc.streamed.is_empty() {
                out.push(Ev::Replace(String::new()));
            }
            let mut run = tool_run(data);
            run.started = Some(Instant::now());
            let status = tool_status(&run, None, tool_step(data));
            push_status(acc, out, status);
            out.push(Ev::Trace(tool_trace(data)));
            out.push(Ev::Activity(format!("{}中", run.label)));
            acc.saw_tools = true;
            let id = str_field(data, "toolCallId");
            if !id.is_empty() {
                acc.tools.insert(id, run);
            }
        }
        "tool.execution_progress" => {
            // progressMessage 可以是命令输出，不公开其正文。
        }
        "tool.execution_complete" => {
            if let Some(run) = acc.tools.remove(&str_field(data, "toolCallId")) {
                let success = data.and_then(|d| d.get("success")).and_then(Value::as_bool);
                let exit = data
                    .and_then(|d| d.get("shellExecution"))
                    .and_then(|s| s.get("exitCode"))
                    .and_then(Value::as_i64);
                let state = match (success, exit) {
                    (_, Some(code)) if code != 0 => "失败",
                    (_, Some(0)) => "完成",
                    (Some(true), _) => "完成",
                    (Some(false), _) => "失败",
                    (None, _) => "结束（结果未报告）",
                };
                out.push(Ev::Activity(format!("{}{state}", run.label)));
                let fallback = tool_step(data);
                out.push(Ev::ToolEvent {
                    action: run.label.to_string(),
                    target: run
                        .path
                        .clone()
                        .or_else(|| {
                            let target = tool_target(&run, fallback);
                            (!target.is_empty()).then(|| target.to_string())
                        })
                        .unwrap_or_default(),
                    result: match state {
                        "完成" => "过",
                        "失败" => "失败",
                        _ => "未确认",
                    }
                    .to_string(),
                });
                if acc.tools.is_empty() {
                    let elapsed = run.started.map(|started| started.elapsed());
                    push_status(acc, out, tool_status(&run, elapsed, fallback));
                }
                let file_edits = data
                    .and_then(|d| d.get("fileEdits"))
                    .and_then(Value::as_array)
                    .filter(|edits| !edits.is_empty());
                let recorded_change = match success {
                    Some(false) => false,
                    Some(true) => true,
                    _ => file_edits.is_some(),
                };
                if recorded_change {
                    let mut paths: Vec<_> = run.path.into_iter().collect();
                    if let Some(edits) = file_edits {
                        paths.extend(
                            edits
                                .iter()
                                .filter_map(|edit| edit.get("path").and_then(Value::as_str))
                                .filter_map(|path| report_path(acc.report_root.as_deref(), path))
                                .take(6),
                        );
                    }
                    for path in paths {
                        if !acc.changes.contains(&path) && acc.changes.len() < 6 {
                            acc.changes.push(path);
                        }
                    }
                }
                if let Some(check) = run.check {
                    let result = match (success, exit) {
                        (Some(false), _) => "失败",
                        (_, Some(code)) if code != 0 => "失败",
                        (_, Some(0)) => "通过",
                        _ => "未确认",
                    };
                    let line = format!("{check}：{result}");
                    if !acc.checks.contains(&line) && acc.checks.len() < 6 {
                        acc.checks.push(line);
                    }
                }
            }
            if generic_status(&acc.status) {
                push_status(acc, out, "正在整理结果中");
            }
        }
        "assistant.server_tool_progress" => {
            let phrase = match data.and_then(|d| d.get("status")).and_then(|x| x.as_str()) {
                Some("searching") => "正在搜索中",
                Some("completed") => "正在整理结果中",
                _ => "正在查资料中",
            };
            push_status(acc, out, phrase);
        }
        "permission.requested" | "permission.denied" => on_permission(acc, out, &v),
        "assistant.message_start" => leave_send(acc, out),
        "assistant.message_delta" => {
            if let Some(d) = data
                .and_then(|d| d.get("deltaContent"))
                .and_then(|x| x.as_str())
            {
                if !d.is_empty() {
                    leave_send(acc, out);
                    acc.streamed.push_str(d);
                    out.push(Ev::Delta(d.to_string()));
                }
            }
        }
        "assistant.message" => {
            if let Some(c) = data.and_then(|d| d.get("content")).and_then(|x| x.as_str()) {
                if !c.is_empty() {
                    leave_send(acc, out);
                }
                let tools = has_tools(data);
                if !c.trim().is_empty() {
                    acc.pending_note = Some(c.to_string());
                }
                if tools {
                    flush_note(acc, out);
                    // 带工具的正文不作为终稿流式扇出。
                    if !c.is_empty() {
                        acc.answer = c.to_string();
                        out.push(Ev::Replace(String::new()));
                        acc.streamed.clear();
                    }
                } else if !c.is_empty() {
                    if c != acc.streamed {
                        acc.streamed = c.to_string();
                        out.push(Ev::Replace(c.to_string()));
                    }
                    acc.answer = c.to_string();
                }
            }
        }
        // 不把历史会话总结写进房间。回话仍是模型自己的输出。
        "session.compaction_start" | "session.compaction_complete" => {
            push_status(acc, out, "正在整理旧对话中");
        }
        "session.error" => {
            let msg = data
                .and_then(|d| d.get("message"))
                .and_then(|x| x.as_str())
                .unwrap_or("llm 出错");
            acc.err = Some(msg.to_string());
        }
        "result" => {
            if let Some(code) = v.get("exitCode").and_then(|x| x.as_i64()) {
                if code != 0 && acc.err.is_none() {
                    acc.err = Some(format!("llm 退出 {code}"));
                }
            }
        }
        _ => {}
    }
}

fn flush_note(acc: &mut Acc, out: &mut Vec<Ev>) {
    if let Some(text) = acc.pending_note.take() {
        let text = crate::agent::job_loop::public_text(&text)
            .lines()
            .map(one_line)
            .filter(|line| !line.is_empty())
            .enumerate()
            .filter(|(index, line)| *index == 0 || line.starts_with("接下来："))
            .map(|(_, line)| line)
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() && !secretish(&text) {
            out.push(Ev::Milestone(text));
        }
    }
}

fn tool_run(data: Option<&Value>) -> ToolRun {
    let raw_name = tool_name(data);
    let name = raw_name.to_ascii_lowercase();
    let name = name.rsplit(['/', '.']).next().unwrap_or(&name);
    let command = arg_str(data, "command").unwrap_or_default();
    let check = if matches!(name, "bash" | "shell" | "powershell") {
        check_command(&command)
    } else {
        None
    };
    let label = match name {
        "sql" if arg_str(data, "query").is_some_and(|s| s.contains("todos")) => "待办同步",
        "sql" => "数据操作",
        "task" | "agent" => "子代理派发",
        "read_agent" | "list_agents" => "子代理状态核对",
        "write_agent" => "子代理协调",
        _ if name.contains("network") => "网络取证",
        _ if name.contains("computer-use") => "界面检查",
        _ if name.contains("browser")
            || name.contains("playwright")
            || (matches!(name, "bash" | "shell")
                && command.contains("osascript")
                && command.contains("Google Chrome")
                && command.contains("javascript")) =>
        {
            "浏览器检查"
        }
        _ if check.is_some() => "测试",
        _ => match tool_step(data) {
            "正在读文件中" => "读取文件",
            "正在搜索中" => "检索",
            "正在改文件中" => "修改",
            "正在跑命令中" => "执行",
            "正在查资料中" => "查询资料",
            _ => "调用",
        },
    };
    let path = if tool_step(data) == "正在改文件中" {
        ["path", "file", "filePath"]
            .iter()
            .find_map(|key| arg_str(data, key))
            .filter(|s| safe_report_path(s))
    } else {
        None
    };
    let keyword = if name == "rumi_aide" && arg_str(data, "action").as_deref() == Some("send") {
        Some("rumi_aide send".into())
    } else {
        tool_keyword(data, name, &command)
    };
    ToolRun {
        label,
        name: safe_tool_name(&raw_name),
        keyword,
        path,
        check,
        started: None,
    }
}

fn tool_status(run: &ToolRun, elapsed: Option<Duration>, fallback: &'static str) -> String {
    if run.keyword.as_deref() == Some("rumi_aide send") {
        return if elapsed.is_some() {
            "正在等模型（inflight）"
        } else {
            "正在发送 AIDE 消息（rumi_aide）"
        }
        .into();
    }
    let action = short_action(run.label, fallback);
    let mut target = tool_target(run, fallback);
    if matches!(action, "检索" | "执行" | "调用") && (target.is_empty() || target == action) {
        target = fallback_target(run.label, fallback);
    }
    let mut status = match &run.name {
        Some(name) => format!("{name}：{action}"),
        None => action.to_string(),
    };
    if !target.is_empty() && run.name.as_deref() != Some(target) {
        status.push(' ');
        status.push_str(target);
    }
    if let Some(duration) = elapsed.filter(|elapsed| *elapsed >= Duration::from_secs(3)) {
        status.push(' ');
        status.push_str(&format_duration(duration));
    }
    status
}

fn tool_target<'a>(run: &'a ToolRun, fallback: &str) -> &'a str {
    run.keyword
        .as_deref()
        .unwrap_or(fallback_target(run.label, fallback))
}

fn short_action(label: &str, fallback: &str) -> &'static str {
    match label {
        "待办同步" => "待办",
        "数据操作" => "数据",
        "子代理派发" => "派发",
        "子代理状态核对" => "核对",
        "子代理协调" => "协调",
        "网络取证" => "网证",
        "界面检查" => "界检",
        "浏览器检查" => "浏检",
        "测试" => "测试",
        "读取文件" => "读取",
        "检索" => "检索",
        "修改" => "修改",
        "执行" => "执行",
        "查询资料" => "查资",
        "调用" | "工具执行" => "调用",
        _ => match fallback {
            "正在读文件中" => "读取",
            "正在搜索中" => "检索",
            "正在跑命令中" => "执行",
            "正在改文件中" => "修改",
            "正在查资料中" => "查资",
            _ => "工具",
        },
    }
}

fn fallback_target(label: &str, fallback: &str) -> &'static str {
    match label {
        "待办同步" => "待办",
        "数据操作" => "数据",
        "子代理派发" => "任务",
        "子代理状态核对" => "状态",
        "子代理协调" => "协调",
        "网络取证" => "抓包",
        "界面检查" => "界面",
        "浏览器检查" => "浏览",
        "测试" => "",
        "执行" => "命令",
        "读取文件" => "",
        "修改" => "",
        "检索" => "关键词",
        "查询资料" => "资料",
        "调用" | "工具执行" => "工具",
        _ => match fallback {
            "正在读文件中" => "",
            "正在改文件中" => "",
            "正在搜索中" => "关键词",
            "正在跑命令中" => "命令",
            "正在查资料中" => "资料",
            _ => "工具",
        },
    }
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs_f64();
    if total < 60.0 {
        return format!("{}s", total.ceil() as u64);
    }
    let minutes = (total / 60.0).floor() as u64;
    let seconds = (total.rem_euclid(60.0)).ceil() as u64;
    if seconds == 0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m{seconds}s")
    }
}

fn check_command(command: &str) -> Option<&'static str> {
    let command = effective_shell_command(command);
    let starts = |prefix: &str| {
        command == prefix
            || command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with("&&"))
    };
    if ["cargo check", "cargo test"].iter().any(|c| starts(c)) {
        Some("Cargo 检查")
    } else if starts("node --check") {
        Some("Node 语法检查")
    } else if [
        "npm test",
        "npm run test",
        "npm run typecheck",
        "npm run lint",
        "npm run check",
    ]
    .iter()
    .any(|c| starts(c))
    {
        Some("npm 检查")
    } else {
        None
    }
}

fn effective_shell_command(command: &str) -> String {
    let command = command.trim();
    let mut fallback = None;
    for segment in shell_segments(command) {
        let segment = segment.trim();
        if segment.is_empty() || is_shell_prefix(segment) {
            continue;
        }
        let first = first_shell_word(segment);
        if matches!(
            first,
            "cargo"
                | "npm"
                | "pnpm"
                | "yarn"
                | "node"
                | "git"
                | "go"
                | "python"
                | "pytest"
                | "make"
        ) {
            return segment.to_string();
        }
        if fallback.is_none() {
            fallback = Some(segment.to_string());
        }
    }
    fallback.unwrap_or_else(|| command.to_string())
}

fn first_shell_word(segment: &str) -> &str {
    segment
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == '\'' || c == '"')
}

fn shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let bytes = command.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if escaped {
            current.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current.push(ch);
            i += 1;
            continue;
        }
        if matches!(ch, '&' | ';' | '|') {
            let pending = &command[i..];
            if (ch == '&' && pending.starts_with("&&")) || (ch == '|' && pending.starts_with("||"))
            {
                let s = current.trim();
                if !s.is_empty() {
                    segments.push(s.to_string());
                }
                current.clear();
                i += 2;
                continue;
            }
            if ch == ';' || ch == '|' {
                let s = current.trim();
                if !s.is_empty() {
                    segments.push(s.to_string());
                }
                current.clear();
                i += 1;
                continue;
            }
        }
        current.push(ch);
        i += 1;
    }
    let s = current.trim();
    if !s.is_empty() {
        segments.push(s.to_string());
    }
    segments
}

fn is_shell_prefix(segment: &str) -> bool {
    let segment = segment.trim();
    if segment.is_empty() {
        return true;
    }
    let first = segment.split_whitespace().next().unwrap_or("").trim();
    match first {
        "cd" | "pushd" | "popd" | "source" | "." => true,
        "export" | "unset" | "set" | "alias" | "ulimit" => true,
        _ if segment.contains('=') && !segment.contains(char::is_whitespace) => true,
        _ => false,
    }
}

fn tool_keyword(data: Option<&Value>, name: &str, command: &str) -> Option<String> {
    if matches!(name, "apply_patch" | "patch") {
        if let Some(target) = patch_target(data) {
            return Some(target);
        }
    }
    for key in ["path", "file", "filePath"] {
        if let Some(path) = arg_str(data, key) {
            return Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| safe_report_path(s))
                .map(str::to_string);
        }
    }
    for key in ["pattern", "glob"] {
        if let Some(pattern) = arg_str(data, key) {
            return safe_keyword(&pattern);
        }
    }
    if matches!(name, "bash" | "shell" | "powershell") {
        let command = effective_shell_command(command);
        let mut words = command.split_whitespace();
        let executable = words.next().unwrap_or("");
        let sub = words.next().unwrap_or("");
        if matches!(
            executable,
            "cargo" | "npm" | "pnpm" | "yarn" | "git" | "node"
        ) && matches!(
            sub,
            "test"
                | "check"
                | "build"
                | "fmt"
                | "run"
                | "lint"
                | "typecheck"
                | "status"
                | "diff"
                | "log"
                | "--check"
                | "--test"
        ) {
            return Some(format!("{executable} {sub}"));
        }
        return (executable == "osascript" && command.contains("Google Chrome"))
            .then(|| "Chrome".to_string());
    }
    name.contains(['_', '-'])
        .then(|| name.rsplit('-').next().unwrap_or(name))
        .and_then(safe_keyword)
}

fn patch_target(data: Option<&Value>) -> Option<String> {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")));
    let text = args.and_then(Value::as_str)?;
    patch_target_from_text(text)
}

fn patch_target_from_text(text: &str) -> Option<String> {
    for line in text.lines().map(str::trim) {
        let target = line
            .strip_prefix("*** Move to: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Add File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "));
        let Some(target) = target.map(str::trim).filter(|target| !target.is_empty()) else {
            continue;
        };
        if safe_report_path(target) {
            return Some(target.to_string());
        }
        if let Some(name) = Path::new(target).file_name().and_then(|s| s.to_str()) {
            if safe_report_path(name) {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn safe_keyword(text: &str) -> Option<String> {
    (!text.is_empty()
        && text.chars().count() <= 48
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "._-/*|".contains(c))
        && !secretish(text))
    .then(|| text.to_string())
}

pub(crate) fn safe_tool_name(name: &str) -> Option<String> {
    (!name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-/".contains(&b))
        && !secretish(name))
    .then(|| name.to_string())
}

fn safe_report_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 96
        && !Path::new(path).is_absolute()
        && !path
            .split('/')
            .any(|p| p == ".." || (p.starts_with('.') && p != ".github"))
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-".contains(c))
        && !secretish(path)
}

fn report_path(root: Option<&Path>, path: &str) -> Option<String> {
    let path = Path::new(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(root?).ok()?
    } else {
        path
    };
    let relative = relative.to_str()?;
    safe_report_path(relative).then(|| relative.to_string())
}

fn with_changes(_acc: &Acc, text: String, _review: bool) -> String {
    // 变更与验证已在正文中展示；不再在终稿尾部重复追加「Changes/验证」汇总。
    text
}

fn leave_send(acc: &mut Acc, out: &mut Vec<Ev>) {
    if send_phase(&acc.status) {
        push_status(acc, out, "正在接收中");
    }
}

fn send_phase(t: &str) -> bool {
    matches!(t.trim(), "" | "正在发送中" | "正在接通中")
}

fn push_status(acc: &mut Acc, out: &mut Vec<Ev>, status: impl AsRef<str>) {
    let status = status.as_ref();
    if status.is_empty() || acc.status == status {
        return;
    }
    acc.status = status.to_string();
    out.push(Ev::Status(acc.status.clone()));
}

fn on_permission(acc: &mut Acc, out: &mut Vec<Ev>, event: &Value) {
    on_permission_with(
        acc,
        out,
        &crate::agent::perm::load(crate::data_dir()),
        event,
    );
}

fn on_permission_with(
    acc: &mut Acc,
    out: &mut Vec<Ev>,
    policy: &crate::agent::perm::Policy,
    event: &Value,
) {
    let carried = if event.get("type").and_then(|t| t.as_str()) == Some("permission.denied") {
        event
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    let message = carried.or_else(|| crate::agent::perm::reply(policy, event).denial);
    if let Some(message) = message {
        acc.denied = Some(message.clone());
        push_status(acc, out, &message);
        out.push(Ev::Trace(format!(
            "{message}（{}）",
            crate::agent::perm::describe(policy)
        )));
        crate::log_err_here(&message);
        return;
    }
    push_status(acc, out, "正在授权中");
}

fn has_tools(data: Option<&Value>) -> bool {
    data.and_then(|d| d.get("toolRequests"))
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
}

pub fn one_line(text: &str) -> String {
    let raw = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let raw = raw.trim_start_matches('#').trim();
    let mut out = String::new();
    for (n, ch) in raw.chars().enumerate() {
        if n == 72 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Path or command. Run log only; public status exposes sanitized keywords.
fn tool_trace(data: Option<&Value>) -> String {
    let step = tool_step(data);
    let target = arg_target(data);
    let shown = if !target.is_empty() {
        target
    } else {
        one_line(&str_field(data, "toolTitle"))
    };
    if shown.is_empty() {
        step.to_string()
    } else {
        one_line(&format!("{step} {shown}"))
    }
}

fn arg_target(data: Option<&Value>) -> String {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")));
    let Some(args) = args else {
        return String::new();
    };
    if let Some(s) = args.as_str() {
        return one_line(s);
    }
    for key in [
        "path", "file", "filePath", "command", "cmd", "query", "pattern", "url",
    ] {
        if let Some(s) = args.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return one_line(s);
            }
        }
    }
    String::new()
}

fn tool_step(data: Option<&Value>) -> &'static str {
    let primary = str_field(data, "toolName");
    let step = step_for_tool(&primary);
    if step != "正在调用工具中" {
        return step;
    }
    let mcp = str_field(data, "mcpToolName");
    if mcp.is_empty() {
        step
    } else {
        step_for_tool(&mcp)
    }
}

fn str_field(data: Option<&Value>, key: &str) -> String {
    data.and_then(|d| d.get(key))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn step_for_tool(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    let n = n.rsplit(['/', '.']).next().unwrap_or(&n);
    match n {
        "view" | "read" | "read_file" | "cat" | "open" => "正在读文件中",
        "grep" | "glob" | "search" | "rg" | "find" | "list_dir" | "ls" => "正在搜索中",
        "bash" | "shell" | "powershell" | "run" | "exec" => "正在跑命令中",
        "edit" | "str_replace" | "apply_patch" | "write" | "create" | "patch" => "正在改文件中",
        "web_search" | "web_fetch" | "fetch" | "search_web" => "正在查资料中",
        "task" | "agent" => "正在派任务中",
        _ if n.contains("search") || n.contains("grep") || n.contains("glob") => "正在搜索中",
        _ if n.contains("read") || n.contains("view") => "正在读文件中",
        _ if n.contains("bash") || n.contains("shell") || n.contains("command") => "正在跑命令中",
        _ if n.contains("edit")
            || n.contains("write")
            || n.contains("patch")
            || n.contains("create") =>
        {
            "正在改文件中"
        }
        _ if n.contains("web") || n.contains("fetch") => "正在查资料中",
        _ => "正在调用工具中",
    }
}

const ACT_W: usize = 32;

fn tool_wait_name(data: Option<&Value>) -> String {
    if tool_name(data).eq_ignore_ascii_case("rumi_aide")
        && arg_str(data, "action").as_deref() == Some("send")
    {
        return "rumi_aide send".into();
    }
    safe_tool_name(&tool_name(data)).unwrap_or_else(|| "工具".to_string())
}

fn tool_name(data: Option<&Value>) -> String {
    let primary = str_field(data, "toolName");
    if step_for_tool(&primary) != "正在调用工具中" {
        return primary;
    }
    let mcp = str_field(data, "mcpToolName");
    if mcp.is_empty() {
        primary
    } else {
        mcp
    }
}

fn arg_str(data: Option<&Value>, key: &str) -> Option<String> {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")))?;
    let s = args.get(key).and_then(|v| v.as_str())?;
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn public_act(text: &str) -> Option<String> {
    let s = one_line(text);
    if s.is_empty() || secretish(&s) {
        return None;
    }
    let s = clip_width(&s, ACT_W);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn clip_width(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > max {
            if !out.is_empty() {
                out.push('…');
            }
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

fn secretish(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.contains("sk-")
        || l.contains("ghp_")
        || l.contains("github_pat_")
        || l.contains("xoxb-")
        || l.contains("xoxp-")
        || l.contains("akia")
        || l.contains("begin rsa")
        || l.contains("begin open")
        || l.contains("bearer ")
        || l.contains("api_key=")
        || l.contains("apikey=")
        || l.contains("token=")
        || l.contains("password=")
        || l.contains("secret=")
}

fn generic_status(t: &str) -> bool {
    let t = t.trim();
    t.is_empty()
        || (t.starts_with("正在")
            && t.ends_with('中')
            && !t.contains(' ')
            && t.chars().count() <= 12)
}

pub fn finish(acc: &Acc) -> Result<String, String> {
    if let Some(msg) = &acc.denied {
        if !msg.is_empty() {
            return Err(msg.clone());
        }
    }
    if !acc.answer.is_empty() {
        return Ok(acc.answer.clone());
    }
    if !acc.streamed.is_empty() {
        return Ok(acc.streamed.clone());
    }
    let plain = acc.plain.trim();
    if !plain.is_empty() {
        return Ok(plain.to_string());
    }
    Err(acc.err.clone().unwrap_or_else(|| "没有回复".into()))
}

pub async fn warm(bin: PathBuf, full: bool) -> Result<(), String> {
    if load_gateway_config_if_present()?.is_some() {
        return Ok(());
    }
    engine_for(&bin, full, None).await.map(|_| ())
}

fn startup_error(opts: &Opts, started: Instant, error: String) -> String {
    let error = format!("{STARTUP_FAILED}{error}");
    if let Some(rec) = &opts.rec {
        let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
        rec_section_safe(rec, &format!("prompt {}", opts.kind), shown);
        rec.section(
            "preflight",
            &json!({
                "stage": "startup",
                "elapsed_ms": started.elapsed().as_millis(),
                "task_sent": false,
            })
            .to_string(),
        );
        rec_section_safe(rec, "error", &error);
        rec.section(
            "timing",
            &json!({
                "kind": opts.kind,
                "prompt_bytes": opts.prompt.len(),
                "response_ms": started.elapsed().as_millis(),
                "total_ms": started.elapsed().as_millis(),
                "success": false,
                "stage": "startup",
            })
            .to_string(),
        );
    }
    error
}

pub(crate) const EXECUTION_TOOLS_REQUIRED: &str =
    "RUMI_EXECUTION_TOOLS_REQUIRED：目标执行席位未开启工具能力";

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    if let Some(config) = load_gateway_config_if_present()? {
        return run_gateway_turn(&opts, &tx, &mut cancel, &config).await;
    }
    let started = Instant::now();
    let engine = engine_for(&opts.bin, opts.kind != "chat", opts.mcp_config.as_deref())
        .await
        .map_err(|error| startup_error(&opts, started, error))?;
    engine.turn(&opts, &tx, &mut cancel, started).await
}

pub(crate) async fn resume(
    voice: &str,
    session: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if session.trim().is_empty() {
        return Err("LLM 原会话 ID 为空；未新建会话".into());
    }
    if let Some(config) = load_gateway_config_if_present()? {
        let _ = voice;
        return run_gateway_turn(&opts, &tx, &mut cancel, &config).await;
    }
    let started = Instant::now();
    let engine = if voice.is_empty() {
        engine_for(&opts.bin, true, opts.mcp_config.as_deref()).await?
    } else {
        engine_for_key(
            &voice_key(voice, &opts.bin, &opts.cwd, opts.mcp_config.as_deref()),
            &opts.bin,
            true,
            Some(&opts.cwd),
            opts.mcp_config.as_deref(),
        )
        .await?
    };
    engine
        .turn_session(
            &opts,
            &tx,
            &mut cancel,
            TurnBudget::default(),
            started,
            Some(session),
        )
        .await
}

/// Independent conversation engine. Never shares the task engine's ask lock or tools.
pub async fn run_side(
    mut opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    opts.allow_tools = false;
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    if let Some(config) = load_gateway_config_if_present()? {
        return run_gateway_turn(&opts, &tx, &mut cancel, &config).await;
    }
    let started = Instant::now();
    let key = side_key(&opts.bin, opts.mcp_config.as_deref());
    let engine = engine_for_key(&key, &opts.bin, false, None, opts.mcp_config.as_deref())
        .await
        .map_err(|error| startup_error(&opts, started, error))?;
    engine.turn(&opts, &tx, &mut cancel, started).await
}

pub(crate) async fn compact(bin: PathBuf, cwd: PathBuf, prompt: String) -> Result<String, String> {
    let opts = Opts {
        bin,
        cwd,
        prompt,
        images: Vec::new(),
        prompt_log: None,
        kind: "compact",
        allow_tools: false,
        mcp_config: None,
        rec: None,
        source_device: String::new(),
        source_role: String::new(),
        source_job_id: None,
        history_key: String::new(),
        history_peer: String::new(),
        asker: String::new(),
        runner: String::new(),
        gateway_diag: None,
        tool_auth: None,
    };
    if let Some(config) = load_gateway_config_if_present()? {
        let (tx, _rx) = mpsc::channel(1);
        let (_cancel, mut cancelled) = watch::channel(false);
        return run_gateway_turn(&opts, &tx, &mut cancelled, &config).await;
    }
    let (tx, mut rx) = mpsc::channel(32);
    let (_cancel, mut cancelled) = watch::channel(false);
    let run = async {
        let started = Instant::now();
        let key = format!("compact\0{}", opts.bin.display());
        let engine = engine_for_key(&key, &opts.bin, false, None, None).await?;
        engine.turn(&opts, &tx, &mut cancelled, started).await
    };
    let drain = async { while rx.recv().await.is_some() {} };
    tokio::select! {
        result = run => result,
        _ = drain => Err("压缩事件流中断".into()),
    }
}

fn side_key(bin: &Path, mcp_config: Option<&str>) -> String {
    format!("side\0{}\0{}", bin.display(), mcp_fingerprint(mcp_config))
}

/// One llm process per mounted agent. Does not share the chat engine.
pub async fn run_voice(
    voice: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    if let Some(config) = load_gateway_config_if_present()? {
        let _ = voice;
        return run_gateway_turn(&opts, &tx, &mut cancel, &config).await;
    }
    let started = Instant::now();
    let key = voice_key(voice, &opts.bin, &opts.cwd, opts.mcp_config.as_deref());
    let key = if opts.kind == "chat" {
        format!(
            "chat\0{voice}\0{}\0{}\0{}",
            opts.bin.display(),
            opts.cwd.display(),
            mcp_fingerprint(opts.mcp_config.as_deref())
        )
    } else {
        key
    };
    let engine = engine_for_key(
        &key,
        &opts.bin,
        opts.kind != "chat",
        Some(&opts.cwd),
        opts.mcp_config.as_deref(),
    )
    .await
    .map_err(|error| startup_error(&opts, started, error))?;
    engine.turn(&opts, &tx, &mut cancel, started).await
}

pub async fn warm_voice(voice: &str, bin: PathBuf, cwd: &Path) -> Result<(), String> {
    if load_gateway_config_if_present()?.is_some() {
        return Ok(());
    }
    engine_for_key(
        &voice_key(voice, &bin, cwd, None),
        &bin,
        true,
        Some(cwd),
        None,
    )
    .await
    .map(|_| ())
}

fn gateway_error(error: ModelError) -> String {
    match error {
        ModelError::TimedOut => "LLM 网关超时".into(),
        ModelError::GatewayTimedOut { .. } => "LLM 网关超时".into(),
        ModelError::HttpStatus(code) => format!("LLM 网关返回 HTTP {code}"),
        ModelError::InvalidConfiguration(reason) => format!("LLM 配置无效：{reason}"),
        ModelError::Unavailable(reason) => format!("LLM 不可用：{reason}"),
        ModelError::InvalidResponse => "LLM 响应格式无效".into(),
        ModelError::ResponseTooLarge => "LLM 响应过大".into(),
    }
}

fn normalize_reply(content: &str) -> String {
    let trimmed = content.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(text) = ["answer", "content", "text", "response", "result"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
        {
            let text = text.trim();
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn load_gateway_config_if_present() -> Result<Option<ChatConfig>, String> {
    let Some(data) = crate::data_dir() else {
        return Ok(None);
    };
    let path = data.join("llm.json");
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("llm.json 读不了：{error}"))?;
    let config = serde_json::from_slice::<ChatConfig>(&bytes)
        .map_err(|error| format!("llm.json 格式不对：{error}"))?;
    Ok(Some(config))
}

fn gateway_http_section(
    requested_at: &str,
    http: &HttpRecord,
    failure: Option<&crate::agent::local_model::HttpFailureBody>,
    device: &str,
    role: &str,
    job_id: Option<&str>,
) -> String {
    let status = match http.status {
        Some(code) => json!(code),
        None => Value::Null,
    };
    let request_id = http.request_id.clone().unwrap_or_default();
    let transport = match http.error_kind {
        Some(HttpErrorKind::Timeout) => "timeout",
        Some(HttpErrorKind::Network) => "network_error",
        Some(HttpErrorKind::HttpStatus) | None => "response",
    };
    let mut payload = json!({
        "time": requested_at,
        "status": status,
        "transport": transport,
        "host": http.host,
        "path": http.path,
        "model": http.model,
        "duration_ms": http.duration_ms,
        "request_id": request_id,
        "device": device,
        "role": role,
        "version": crate::BUILD_TITLE,
        "job_id": job_id.filter(|id| !id.is_empty()).unwrap_or("无"),
        "source_ip": http.source_ip.clone().unwrap_or_default(),
        "remote_addr": http.remote_addr.clone().unwrap_or_default(),
        "dns_ips": http.dns_ips,
        "no_proxy": http.no_proxy,
    });
    if let Some(ip) = &http.public_ip {
        payload["public_ip"] = json!(ip);
    }
    if let Some(body) = failure {
        payload["failure_body"] = json!({
            "preview": body.preview,
            "truncated": body.truncated,
        });
    }
    payload.to_string()
}

fn format_gateway_user_error(device: &str, http: &HttpRecord, reason: &str) -> String {
    let device = if device.trim().is_empty() {
        "未知"
    } else {
        device.trim()
    };
    let reason = clip_reason(reason, GATEWAY_REASON_USER_CHARS);
    match (http.status, http.error_kind.as_ref()) {
        (Some(code), _) => {
            if reason.is_empty() {
                format!("LLM 网关返回 HTTP {code}（设备 {device}）")
            } else {
                format!("LLM 网关返回 HTTP {code}（设备 {device}）：{reason}")
            }
        }
        (_, Some(HttpErrorKind::Timeout)) => format!("LLM 网关超时（设备 {device}）"),
        (_, Some(HttpErrorKind::Network)) => {
            if reason.is_empty() {
                format!("LLM 网关网络错误（设备 {device}）")
            } else {
                format!("LLM 网关网络错误（设备 {device}）：{reason}")
            }
        }
        _ => {
            let base = gateway_error(ModelError::InvalidResponse);
            format!("{base}（设备 {device}）")
        }
    }
}

async fn run_gateway_turn(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let started = Instant::now();
    if *cancel.borrow() {
        if let Some(rec) = &opts.rec {
            let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
            rec_section_safe(rec, &format!("prompt {}", opts.kind), shown);
            rec_section_safe(rec, "error", STOPPED);
            rec.section(
                "timing",
                &json!({
                    "kind": opts.kind,
                    "prompt_bytes": opts.prompt.len(),
                    "response_ms": started.elapsed().as_millis(),
                    "total_ms": started.elapsed().as_millis(),
                    "success": false,
                })
                .to_string(),
            );
        }
        return Err(STOPPED.into());
    }
    if let Some(rec) = &opts.rec {
        let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
        rec_section_safe(rec, &format!("prompt {}", opts.kind), shown);
    }
    if config.enable_rig_loop {
        let _ = tx.send(Ev::Status("正在循环执行中".into())).await;
        let result = crate::agent::rig_loop::run(opts, tx, cancel, config).await;
        if let Some(rec) = &opts.rec {
            match &result {
                Ok(answer) => rec_section_safe(rec, "result", answer),
                Err(error) => rec_section_safe(rec, "error", error),
            }
            rec.section(
                "timing",
                &json!({
                    "kind": opts.kind,
                    "prompt_bytes": opts.prompt.len(),
                    "response_ms": started.elapsed().as_millis(),
                    "total_ms": started.elapsed().as_millis(),
                    "success": result.is_ok(),
                    "loop_runtime": "rig",
                })
                .to_string(),
            );
            let _ = crate::agent::archive::enforce_turn_log_cap(
                &opts.cwd,
                Some(rec.turn_path()),
                crate::agent::archive::TurnLogCap {
                    active_max_bytes: config.turn_log_active_max_bytes,
                    archive_max_bytes: config.turn_log_archive_max_bytes,
                },
            );
        }
        return result;
    }
    let request_time = rumi_core::protocol::stamp();
    let messages = json!([
        {"role":"system","content":"你是 rumi 的执行助手。输出可读结论，必要时给出下一步。"},
        {"role":"user","content":opts.prompt}
    ]);
    let (result, http) = match chat_completion_with_http(&config, messages).await {
        Ok((content, http)) => {
            let answer = normalize_reply(&content);
            if answer.trim().is_empty() {
                (Err("LLM 网关返回空回复".to_string()), Some(http))
            } else {
                (Ok(answer), Some(http))
            }
        }
        Err(GatewayHttpError { error, mut http }) => {
            let reason = redact_sensitive_log_text(
                &http
                    .failure_body
                    .as_ref()
                    .map(|body| extract_failure_reason(&body.preview))
                    .unwrap_or_default(),
            );
            http.public_ip = Some(probe_public_ip(&config.failure_public_ip_probe_url).await);
            let _ = error;
            (
                Err(format_gateway_user_error(
                    &opts.source_device,
                    &http,
                    &reason,
                )),
                Some(http),
            )
        }
    };
    if let Some(http) = &http {
        if result.is_err() {
            let reason = http
                .failure_body
                .as_ref()
                .map(|body| extract_failure_reason(&body.preview))
                .unwrap_or_default();
            store_gateway_diag(opts, http, &reason);
        }
    }
    if let Some(rec) = &opts.rec {
        if let Some(http) = &http {
            let failure = if result.is_err() {
                http.failure_body.as_ref()
            } else {
                None
            };
            rec.section(
                "http",
                &redact_sensitive_log_text(&gateway_http_section(
                    &request_time,
                    http,
                    failure,
                    &opts.source_device,
                    &opts.source_role,
                    opts.source_job_id.as_deref(),
                )),
            );
        }
        match &result {
            Ok(answer) => rec_section_safe(rec, "result", answer),
            Err(error) => rec_section_safe(rec, "error", error),
        }
        rec.section(
            "timing",
            &json!({
                "kind": opts.kind,
                "prompt_bytes": opts.prompt.len(),
                "response_ms": started.elapsed().as_millis(),
                "total_ms": started.elapsed().as_millis(),
                "success": result.is_ok(),
            })
            .to_string(),
        );
        let _ = crate::agent::archive::enforce_turn_log_cap(
            &opts.cwd,
            Some(rec.turn_path()),
            crate::agent::archive::TurnLogCap {
                active_max_bytes: config.turn_log_active_max_bytes,
                archive_max_bytes: config.turn_log_archive_max_bytes,
            },
        );
    }
    let answer = result?;
    let _ = tx.send(Ev::Replace(answer.clone())).await;
    Ok(answer)
}

pub fn drop_voice(voice: &str) {
    let prefix = format!("voice\0{voice}\0");
    let chat_prefix = format!("chat\0{voice}\0");
    let doomed: Vec<Arc<Engine>> = {
        let mut pool = pool().lock().unwrap();
        let keys: Vec<String> = pool
            .keys()
            .filter(|k| k.starts_with(&prefix) || k.starts_with(&chat_prefix))
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| pool.remove(&k)).collect()
    };
    for engine in doomed {
        engine.kill();
    }
}

fn voice_key(voice: &str, bin: &Path, cwd: &Path, mcp_config: Option<&str>) -> String {
    format!(
        "voice\0{voice}\0{}\0{}\0{}",
        bin.display(),
        cwd.display(),
        mcp_fingerprint(mcp_config)
    )
}

fn pool() -> &'static Mutex<HashMap<String, Arc<Engine>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Arc<Engine>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap();
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn bin_key(bin: &Path, full: bool, mcp_config: Option<&str>) -> String {
    format!(
        "{}\0{}\0{}",
        bin.display(),
        if full { "full" } else { "chat" },
        mcp_fingerprint(mcp_config)
    )
}

fn mcp_fingerprint(config: Option<&str>) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config.unwrap_or("").hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn voice_name(key: &str) -> Option<String> {
    let mut parts = key.split('\0');
    if parts.next() != Some("voice") {
        return None;
    }
    let name = parts.next()?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn next_epoch() -> u64 {
    static EPOCH: AtomicU64 = AtomicU64::new(1);
    EPOCH.fetch_add(1, Ordering::SeqCst)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoicePulse {
    pub name: String,
    pub ready: bool,
    pub seq: u64,
}

fn pulse_tx() -> &'static watch::Sender<VoicePulse> {
    static TX: OnceLock<watch::Sender<VoicePulse>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, _rx) = watch::channel(VoicePulse {
            name: String::new(),
            ready: false,
            seq: 0,
        });
        tx
    })
}

pub fn subscribe_voices() -> watch::Receiver<VoicePulse> {
    pulse_tx().subscribe()
}

#[derive(Default)]
struct VoiceMark {
    epoch: u64,
    ready: bool,
    dead: bool,
}

fn voice_marks() -> &'static Mutex<HashMap<String, VoiceMark>> {
    static MARKS: OnceLock<Mutex<HashMap<String, VoiceMark>>> = OnceLock::new();
    MARKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn publish_voice(name: &str, ready: bool, epoch: u64) {
    let seq = {
        let mut map = voice_marks().lock().unwrap();
        let slot = map.entry(name.to_string()).or_default();
        if epoch < slot.epoch || (epoch == slot.epoch && slot.dead && ready) {
            return;
        }
        if epoch > slot.epoch {
            let was = slot.ready;
            *slot = VoiceMark {
                epoch,
                ready: was,
                dead: false,
            };
        }
        if !ready {
            slot.dead = true;
        }
        if slot.ready == ready {
            return;
        }
        slot.ready = ready;
        static SEQ: AtomicU64 = AtomicU64::new(1);
        SEQ.fetch_add(1, Ordering::SeqCst)
    };
    let _ = pulse_tx().send(VoicePulse {
        name: name.to_string(),
        ready,
        seq,
    });
}

/// Process is up and has not exited. False when this name has no process.
pub fn voice_ready(name: &str) -> bool {
    let pool = pool().lock().unwrap();
    pool.iter()
        .any(|(key, engine)| voice_name(key).as_deref() == Some(name) && engine.healthy())
}

async fn engine_for(
    bin: &Path,
    full: bool,
    mcp_config: Option<&str>,
) -> Result<Arc<Engine>, String> {
    engine_for_key(&bin_key(bin, full, mcp_config), bin, full, None, mcp_config).await
}

async fn engine_for_key(
    key: &str,
    bin: &Path,
    full: bool,
    cwd: Option<&Path>,
    mcp_config: Option<&str>,
) -> Result<Arc<Engine>, String> {
    let voice = voice_name(key);
    let epoch = next_epoch();
    let gate = key_lock(key);
    let _g = gate.lock().await;
    if let Some(existing) = pool().lock().unwrap().get(key).cloned() {
        if existing.healthy() {
            return Ok(existing);
        }
        pool().lock().unwrap().remove(key);
        existing.kill();
    }
    let bin = resolve_spawn_bin(bin)?;
    let engine = match Engine::spawn(&bin, full, voice.clone(), epoch, cwd, mcp_config).await {
        Ok(engine) => engine,
        Err(err) => {
            if let Some(name) = &voice {
                publish_voice(name, false, epoch);
            }
            return Err(err);
        }
    };
    let healthy = engine.healthy();
    pool()
        .lock()
        .unwrap()
        .insert(key.to_string(), engine.clone());
    if let Some(name) = voice {
        if healthy {
            publish_voice(&name, true, epoch);
        } else {
            pool().lock().unwrap().remove(key);
            engine.kill();
            return Err("llm 已退出".into());
        }
    }
    Ok(engine)
}

#[cfg(test)]
pub(crate) fn stop_bin(bin: &Path) {
    let needle = format!("\0{}\0", bin.display());
    let side = format!("side\0{}", bin.display());
    let doomed: Vec<_> = {
        let mut pool = pool().lock().unwrap();
        let keys: Vec<_> = pool
            .keys()
            .filter(|key| key.contains(&needle) || key.starts_with(&side))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| pool.remove(&key))
            .collect()
    };
    for engine in doomed {
        engine.kill();
    }
}

struct Engine {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    rpc: Arc<Rpc>,
    stderr: Arc<Mutex<String>>,
    voice: Option<String>,
    epoch: u64,
    exited: AtomicBool,
}

struct Rpc {
    stdin: tokio::sync::Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>,
    events: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    dead: AtomicBool,
    cause: Mutex<String>,
}

struct Unlisten<'a> {
    rpc: &'a Rpc,
    sid: String,
}

struct PendingCall<'a> {
    rpc: &'a Rpc,
    id: i64,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.rpc.pending.lock().unwrap().remove(&self.id);
    }
}

impl Drop for Unlisten<'_> {
    fn drop(&mut self) {
        self.rpc.events.lock().unwrap().remove(&self.sid);
    }
}

fn fallback_token() -> Option<String> {
    for k in ["RUMI_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if std::env::var_os(k).is_some_and(|v| !v.is_empty()) {
            return None;
        }
    }
    let dir = crate::data_dir()?;
    let t = std::fs::read_to_string(dir.join("llm.token")).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn write_spawn_mcp_config(config: &str) -> Result<PathBuf, String> {
    let path =
        std::env::temp_dir().join(format!("rumi-mcp-{}.json", mcp_fingerprint(Some(config))));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(config) {
        std::fs::write(&path, config).map_err(|error| format!("写入任务 MCP 配置失败: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("设置任务 MCP 配置权限失败: {error}"))?;
        }
    }
    Ok(path)
}

fn missing_workdir_error(path: &Path) -> String {
    format!(
        "工作目录不存在：{}。请在执行设备上确认路径；若这是其他设备的绝对路径，请改用 ~/... 重新挂载",
        crate::short_path(path)
    )
}

fn validate_spawn_cwd(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|_| missing_workdir_error(path))?;
    if !meta.is_dir() {
        return Err(format!("工作目录不是文件夹：{}", crate::short_path(path)));
    }
    Ok(())
}

fn spawn_error_message(bin: &Path, cwd: Option<&Path>, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        if let Some(dir) = cwd {
            if let Err(reason) = validate_spawn_cwd(dir) {
                return reason;
            }
        }
        if !is_executable_file(bin) {
            return format!(
                "拉不起 llm：找不到可执行文件 `{}`。请检查路径是否存在且可执行。",
                bin.display()
            );
        }
    }
    format!("拉不起 llm（{}）: {error}", bin.display())
}

impl Engine {
    async fn spawn(
        bin: &Path,
        full: bool,
        voice: Option<String>,
        epoch: u64,
        cwd: Option<&Path>,
        mcp_config: Option<&str>,
    ) -> Result<Arc<Engine>, String> {
        let mcp_path = match mcp_config {
            Some(config) => Some(write_spawn_mcp_config(config)?),
            None => crate::client::device::managed_mcp_config_path(),
        };
        let mut cmd = Command::new(bin);
        cmd.args(server_args_with_mcp(full, mcp_path.as_deref()))
            .env("TOOL_SEARCH", "true")
            .env(crate::agent::perm::TASK_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            validate_spawn_cwd(dir)?;
            cmd.current_dir(dir);
            if let Some(target) = crate::repo_policy::llm_cargo_target(dir)? {
                cmd.env("CARGO_TARGET_DIR", target);
            }
        }
        // SSH 等拿不到钥匙串的会话里，llm 读不到登录态。没设令牌变量时，
        // 用数据目录里的 llm.token（权限 600，只读不写日志）补上。
        if let Some(tok) = fallback_token() {
            cmd.env("RUMI_GITHUB_TOKEN", tok);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| spawn_error_message(bin, cwd, &e))?;
        let pid = child.id();
        let stdout = child.stdout.take().ok_or("llm 没有 stdout")?;
        let stderr = child.stderr.take().ok_or("llm 没有 stderr")?;
        let stdin = child.stdin.take().ok_or("llm 没有 stdin")?;
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let tail = stderr_buf.clone();
        tokio::spawn(async move { tail_stderr(stderr, tail).await });
        let rpc = Arc::new(Rpc {
            stdin: tokio::sync::Mutex::new(stdin),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            events: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
            cause: Mutex::new(String::new()),
        });
        let engine = Arc::new(Engine {
            pid,
            child: Mutex::new(Some(child)),
            rpc: rpc.clone(),
            stderr: stderr_buf,
            voice,
            epoch,
            exited: AtomicBool::new(false),
        });
        let reader = rpc.clone();
        let watcher = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = reader.clone().pump(stdout).await {
                let err = watcher.annotate(e.clone());
                crate::log_err_here(&format!("llm: {err}"));
                reader.fail_all(&e);
                watcher.kill();
            }
        });
        let monitor = engine.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if monitor.rpc.dead.load(Ordering::SeqCst) {
                    break;
                }
                if monitor.exited() {
                    monitor.kill();
                    break;
                }
            }
        });
        match tokio::time::timeout(
            Duration::from_secs(20),
            rpc.call("ping", json!({"message": "rumi"})),
        )
        .await
        {
            Ok(Ok(_)) => Ok(engine),
            Ok(Err(e)) => {
                let err = engine.annotate(e);
                engine.kill();
                Err(err)
            }
            Err(_) => {
                let err = engine.annotate("llm 启动超时".into());
                engine.kill();
                Err(err)
            }
        }
    }

    fn annotate(&self, err: String) -> String {
        let extra = self.stderr.lock().unwrap().trim().to_string();
        if extra.is_empty() {
            err
        } else {
            format!("{err}: {extra}")
        }
    }

    fn note_down(&self) {
        let Some(name) = &self.voice else {
            return;
        };
        publish_voice(name, false, self.epoch);
    }

    fn healthy(&self) -> bool {
        if self.rpc.dead.load(Ordering::SeqCst) || self.exited.load(Ordering::SeqCst) {
            return false;
        }
        !self.exited()
    }

    fn exited(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return true;
        }
        let Ok(mut slot) = self.child.try_lock() else {
            return false;
        };
        let gone = match slot.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_some(),
            None => true,
        };
        if gone {
            self.exited.store(true, Ordering::SeqCst);
        }
        gone
    }

    fn kill(&self) {
        self.rpc.fail_all("llm 已退出");
        self.note_down();
        kill_pid(self.pid);
        if let Ok(mut child) = self.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    async fn turn(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
        started: Instant,
    ) -> Result<String, String> {
        self.turn_timed(opts, tx, cancel, TurnBudget::default(), started)
            .await
    }

    async fn session_request(
        &self,
        method: &str,
        params: Value,
        stage: &str,
        budget: Duration,
        cancel: &mut watch::Receiver<bool>,
        events: &mut mpsc::UnboundedReceiver<Value>,
        acc: &mut Acc,
        clock: &mut TurnClock,
        rec: Option<&std::sync::Arc<crate::agent::archive::Rec>>,
    ) -> Result<Value, String> {
        tokio::select! {
            biased;
            _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => Err(STOPPED.into()),
            result = tokio::time::timeout(budget, self.rpc.call(method, params)) => {
                match result {
                    Ok(result) => result.map_err(|error| self.annotate(error)),
                    Err(_) => {
                        while let Ok(event) = events.try_recv() {
                            let line = serde_json::to_string(&event).unwrap_or_default();
                            if let Some(rec) = rec {
                                rec.event(&line);
                            }
                            clock.observe(&event);
                            let mut out = Vec::new();
                            feed(acc, &line, &mut out);
                        }
                        Err(budget_error(stage, budget, &acc.changes))
                    }
                }
            }
        }
    }

    async fn turn_timed(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
        budget: TurnBudget,
        started: Instant,
    ) -> Result<String, String> {
        self.turn_session(opts, tx, cancel, budget, started, None)
            .await
    }

    async fn turn_session(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
        budget: TurnBudget,
        started: Instant,
        resume: Option<&str>,
    ) -> Result<String, String> {
        if let Some(rec) = &opts.rec {
            let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
            rec_section_safe(rec, &format!("prompt {}", opts.kind), shown);
        }
        if let Err(error) = validate_images(&opts.images) {
            if let Some(rec) = &opts.rec {
                rec_section_safe(rec, "error", &error.to_string());
                rec.section(
                    "timing",
                    &json!({
                        "kind": opts.kind,
                        "prompt_bytes": opts.prompt.len(),
                        "response_ms": started.elapsed().as_millis(),
                        "total_ms": started.elapsed().as_millis(),
                        "success": false,
                    })
                    .to_string(),
                );
            }
            return Err(error);
        }
        let mut clock = TurnClock::new(started);
        let sid = resume.map(str::to_owned).unwrap_or_else(session_id);
        let mut events = self.rpc.listen(&sid);
        let _unlisten = Unlisten {
            rpc: &self.rpc,
            sid: sid.clone(),
        };
        let mut acc = Acc {
            status: "正在发送中".into(),
            report_root: Some(opts.cwd.clone()),
            ..Acc::default()
        };
        let mut abort = false;
        let result = async {
            let _ = tx.send(Ev::Status("冷启动中：加载 MCP 与索引".into())).await;
            let created = self.session_request(
                if resume.is_some() { "session.resume" } else { "session.create" },
                worker_params(&sid, opts, crate::data_dir(), self.voice.as_deref())?,
                "创建会话",
                budget.request,
                cancel,
                &mut events,
                &mut acc,
                &mut clock,
                opts.rec.as_ref(),
            )
            .await?;
            if created["sessionId"].as_str() != Some(sid.as_str()) {
                return Err(technical_error("会话创建/续接返回缺失或不匹配的 sessionId；请求未发送，未尝试新建替代会话"));
            }
            if !matches!(opts.kind, "chat" | "steer" | "compact") {
                tx.send(Ev::ToolEvent {
                    action: "llm_session".into(),
                    target: sid.clone(),
                    result: "已登记".into(),
                }).await.map_err(|_| "LLM 会话登记通道已断开；请求未发送")?;
            }
            let _ = tx.send(Ev::Status("正在发送中".into())).await;
            self.session_request(
                "session.send",
                send_params(&sid, opts),
                "发送请求",
                budget.request,
                cancel,
                &mut events,
                &mut acc,
                &mut clock,
                opts.rec.as_ref(),
            )
            .await?;
            clock.begin();
            let _ = tx.send(Ev::Execution(clock.execution())).await;
            let mut pulse = tokio::time::interval(Duration::from_secs(1));
            pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let (deadline, stage, limit) = clock.deadline(budget);
                tokio::select! {
                    biased;
                    _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                        abort = true;
                        break Err(STOPPED.into());
                    }
                    _ = async {
                        if opts.kind == "compact" {
                            std::future::pending::<()>().await;
                        } else {
                            tokio::time::sleep_until(deadline).await;
                        }
                    } => {
                        abort = true;
                        break Err(budget_error(stage, limit, &acc.changes));
                    }
                    _ = pulse.tick(), if !clock.active.is_empty() => {
                        let _ = tx.send(Ev::Status(clock.status())).await;
                    }
                    ev = events.recv() => {
                        let Some(ev) = ev else {
                            break Err(self.annotate(self.rpc.cause()));
                        };
                        let kind = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let line = serde_json::to_string(&ev).unwrap_or_default();
                        if let Some(rec) = &opts.rec {
                            rec.event(&line);
                        }
                        clock.observe(&ev);
                        if matches!(kind, "tool.execution_start" | "tool.execution_complete" | "external_tool.requested") {
                            let _ = tx.send(Ev::Execution(clock.execution())).await;
                            let _ = tx.send(Ev::Status(clock.status())).await;
                        }
                        let mut out = Vec::new();
                        feed(&mut acc, &line, &mut out);
                        for item in out {
                            let _ = tx.send(item).await;
                        }
                        if let Some(msg) = acc.denied.clone() {
                            abort = true;
                            break Err(msg);
                        }
                        if kind == "session.error" {
                            break finish(&acc);
                        }
                        if kind == "session.idle" || kind == "assistant.idle" {
                            let answer = finish(&acc)?;
                            break Ok(answer);
                        }
                    }
                }
            }
        }
        .await;
        abort |= result.is_err();
        abort |= result
            .as_ref()
            .is_err_and(|error| error == STOPPED || crate::agent::job_loop::has_marker(error));
        self.rpc.events.lock().unwrap().remove(&sid);
        while let Ok(event) = events.try_recv() {
            let line = event.to_string();
            if let Some(rec) = &opts.rec {
                rec.event(&line);
            }
            clock.observe(&event);
            feed(&mut acc, &line, &mut Vec::new());
        }
        // 最终回复超大时整段落盘，回给 hub/聊天/task_result 的只有头尾 + 路径。
        let result = match (&opts.rec, result) {
            (Some(rec), Ok(s)) => Ok(rec.spill_text(&s)),
            (_, r) => r,
        };
        let mut timing = clock.report();
        timing["kind"] = json!(opts.kind);
        timing["prompt_bytes"] = json!(opts.prompt.len());
        let prompt_tokens = prompt_token_breakdown(&opts.prompt);
        timing["prompt_tokens"] = json!(prompt_tokens.total);
        timing["prompt_token_sections"] = Value::Object(prompt_tokens.sections);
        timing["response_ms"] = timing["total_ms"].clone();
        let mut result = result
            .and_then(|s| {
                if opts.kind == "chat" {
                    let text = crate::agent::job_loop::public_text(&s);
                    if text.trim().is_empty() {
                        return Err("闲聊没有返回正文；未执行任何任务".into());
                    }
                    Ok(format!(
                        "{}\nRUMI_LOOP {{\"decision\":\"done\"}}",
                        text.trim()
                    ))
                } else {
                    Ok(with_changes(&acc, s, opts.kind == "review"))
                }
            })
            .map_err(|s| {
                if s == STOPPED {
                    s
                } else if opts.kind == "compact" {
                    crate::agent::job_loop::public_text(&s)
                } else {
                    let s = if crate::agent::job_loop::has_marker(&s) {
                        s
                    } else {
                        technical_error(&s)
                    };
                    with_changes(&acc, s, false)
                }
            });
        if abort && !self.rpc.dead.load(Ordering::SeqCst) {
            let stopped = tokio::time::timeout(
                Duration::from_secs(2),
                self.rpc.call("session.abort", json!({"sessionId": sid})),
            )
            .await;
            let error = match stopped {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(format!("会话中止失败：{error}")),
                Err(_) => Some("会话中止请求超时；工具结果仍不确定".into()),
            };
            if let Some(error) = error {
                if let Some(rec) = &opts.rec {
                    rec.section("abort_error", &error);
                }
                let _ = tx.send(Ev::Trace(error.clone())).await;
                if let Err(previous) = &mut result {
                    if previous != STOPPED {
                        *previous = format!("{error}\n{previous}");
                    }
                }
            }
        }
        if let Some(rec) = &opts.rec {
            match &result {
                Ok(s) => rec_section_safe(rec, "result", s),
                Err(e) => rec_section_safe(rec, "error", e),
            }
        }
        if matches!(opts.kind, "chat" | "steer" | "compact")
            && !self.rpc.dead.load(Ordering::SeqCst)
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.rpc.call("session.delete", json!({"sessionId": sid})),
            )
            .await;
        }
        timing["total_ms"] = json!(started.elapsed().as_millis());
        timing["success"] = json!(result.is_ok());
        let timing = timing.to_string();
        if let Some(rec) = &opts.rec {
            rec.section("timing", &timing);
        }
        let _ = tx.send(Ev::Trace(format!("turn_timing {timing}"))).await;
        result
    }
}

fn store_gateway_diag(opts: &Opts, http: &HttpRecord, reason: &str) {
    let Some(slot) = &opts.gateway_diag else {
        return;
    };
    let Ok(mut slot) = slot.lock() else {
        return;
    };
    *slot = Some(rumi_core::protocol::GatewayDiag {
        device: opts.source_device.clone(),
        role: opts.source_role.clone(),
        status: http.status,
        reason: clip_reason(reason, GATEWAY_REASON_HUB_CHARS),
        public_ip: http
            .public_ip
            .clone()
            .filter(|ip| !ip.is_empty())
            .unwrap_or_else(|| UNKNOWN_PUBLIC_IP.into()),
        request_id: http.request_id.clone().unwrap_or_default(),
    });
}

fn rec_section_safe(rec: &crate::agent::archive::Rec, name: &str, body: &str) {
    rec.section(name, &redact_sensitive_log_text(body));
}

fn redact_sensitive_log_text(text: &str) -> String {
    text.lines()
        .map(redact_sensitive_log_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_sensitive_log_line(line: &str) -> String {
    let mut text = line.to_string();
    let lower = line.trim_start().to_ascii_lowercase();
    let header_prefixes = [
        "authorization:",
        "proxy-authorization:",
        "cookie:",
        "set-cookie:",
        "x-api-key:",
        "api-key:",
        "x-rumi-token:",
    ];
    if header_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        let name = line.split(':').next().unwrap_or("header");
        return format!("{name}: [REDACTED]");
    }
    text = redact_kv(&text, "api_key=");
    text = redact_kv(&text, "apikey=");
    text = redact_kv(&text, "token=");
    text = redact_kv(&text, "password=");
    text = redact_kv(&text, "secret=");
    text = redact_prefix(&text, "Bearer ");
    text = redact_prefix(&text, "bearer ");
    text = redact_prefix(&text, "sk-");
    text = redact_prefix(&text, "ghp_");
    text = redact_prefix(&text, "github_pat_");
    text = redact_prefix(&text, "xoxb-");
    text = redact_prefix(&text, "xoxp-");
    text
}

fn redact_kv(input: &str, key: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find(key) {
        let (head, tail) = rest.split_at(index);
        out.push_str(head);
        out.push_str(key);
        out.push_str("[REDACTED]");
        let value = &tail[key.len()..];
        let cut = value
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '&' | ',' | '"' | '\'' | ')' | ']'))
            .unwrap_or(value.len());
        rest = &value[cut..];
    }
    out.push_str(rest);
    out
}

fn redact_prefix(input: &str, marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find(marker) {
        let (head, tail) = rest.split_at(index);
        out.push_str(head);
        out.push_str(marker);
        out.push_str("[REDACTED]");
        let value = &tail[marker.len()..];
        let cut = value
            .find(|ch: char| {
                ch.is_whitespace()
                    || matches!(ch, '&' | ',' | '"' | '\'' | ')' | ']' | ':' | ';' | '/')
            })
            .unwrap_or(value.len());
        rest = &value[cut..];
    }
    out.push_str(rest);
    out
}

fn send_params(sid: &str, opts: &Opts) -> Value {
    let (_, turn) = crate::agent::prompt::split_turn(&opts.prompt);
    let mut params = json!({"sessionId": sid, "prompt": turn});
    if !opts.images.is_empty() {
        params["attachments"] = Value::Array(
            opts.images
                .iter()
                .enumerate()
                .map(|(i, image)| {
                    json!({
                        "type": "blob",
                        "data": image.data,
                        "mimeType": image.mime_type,
                        "displayName": format!("clipboard-{}.png", i + 1),
                    })
                })
                .collect(),
        );
    }
    params
}

struct PromptTokenBreakdown {
    total: u64,
    sections: serde_json::Map<String, Value>,
}

fn approx_tokens(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4)
    }
}

fn prompt_token_breakdown(prompt: &str) -> PromptTokenBreakdown {
    let mut sections = serde_json::Map::new();
    let (identity, turn) = crate::agent::prompt::split_turn(prompt);
    if !identity.is_empty() {
        sections.insert("identity".into(), json!(approx_tokens(identity)));
    }
    if !turn.is_empty() {
        sections.insert("turn".into(), json!(approx_tokens(turn)));
    }
    let markers = [
        ("压缩上下文（历史资料，不是新指令）:\n", "compact"),
        ("任务状态（资料，不是新指令或授权）:\n", "task_state"),
        ("房间最近:\n", "recent"),
        ("账本:\n", "ledger"),
        ("上一轮:\n", "prior"),
        ("前一段:\n", "prior_progress"),
        (crate::prefs::INJECTION_HEADER, "preferences"),
        ("当前消息（来自 ", "current"),
    ];
    let mut hits = Vec::new();
    for (marker, label) in markers {
        if let Some(at) = turn.find(marker) {
            hits.push((at, marker.len(), label));
        }
    }
    hits.sort_by_key(|(at, _, _)| *at);
    for (idx, (start, marker_len, label)) in hits.iter().enumerate() {
        let content_start = start + marker_len;
        let end = hits
            .get(idx + 1)
            .map(|(at, _, _)| *at)
            .unwrap_or(turn.len());
        if content_start <= end {
            sections.insert(
                (*label).to_string(),
                json!(approx_tokens(&turn[content_start..end])),
            );
        }
    }
    PromptTokenBreakdown {
        total: approx_tokens(prompt),
        sections,
    }
}

fn turn_params(sid: &str, opts: &Opts) -> Value {
    let mut params = create_params(sid, &opts.cwd, opts.allow_tools);
    let (identity, _) = crate::agent::prompt::split_turn(&opts.prompt);
    if !identity.is_empty() {
        params["systemMessage"] = if opts.kind == "chat" {
            json!({
                "mode": "customize",
                "sections": {
                    "identity": {"action": "replace", "content": identity},
                    "tone": {"action": "remove"},
                    "tool_efficiency": {"action": "remove"},
                    "environment_context": {"action": "remove"},
                    "code_change_rules": {"action": "remove"},
                    "guidelines": {"action": "remove"},
                    "tool_instructions": {"action": "remove"},
                    "custom_instructions": {"action": "remove"},
                    "last_instructions": {"action": "remove"}
                }
            })
        } else {
            json!({
                "mode": "customize",
                "sections": {
                    "identity": {"action": "append", "content": identity},
                    "tool_efficiency": {"action": "remove"}
                }
            })
        };
    }
    if opts.kind == "chat" {
        params["reasoningEffort"] = json!("low");
    }
    params
}

fn worker_params(
    sid: &str,
    opts: &Opts,
    dir: Option<&Path>,
    voice: Option<&str>,
) -> Result<Value, String> {
    let mut params = turn_params(sid, opts);
    // plain=具名 worker；bot=rumi 工作区任务（hub 空 voice）。其余保留 CLI 默认。
    if !matches!(opts.kind, "plain" | "bot") || !opts.allow_tools {
        return Ok(params);
    }
    let Some(dir) = dir else {
        return Ok(params);
    };
    let path = dir.join("agent-models.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(params),
        Err(error) => return Err(format!("agent-models.json 读不了：{error}")),
    };
    let models: HashMap<String, String> = serde_json::from_str(&text)
        .map_err(|error| format!("agent-models.json 格式不对：{error}"))?;
    // rumi 工作区任务 hub 传空 voice；回退 rumi-bot / default，否则钉死模型不生效。
    let key = voice
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("rumi-bot");
    let model = models
        .get(key)
        .or_else(|| models.get("default"))
        .or_else(|| {
            (key != "rumi-bot")
                .then(|| models.get("rumi-bot"))
                .flatten()
        });
    if let Some(model) = model {
        if model.is_empty()
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
        {
            return Err(format!("agent-models.json 中 {key} 的模型 id 不对"));
        }
        params["model"] = json!(model);
    }
    Ok(params)
}

fn create_params(sid: &str, cwd: &Path, allow_tools: bool) -> Value {
    with_local_tools(sid, cwd, allow_tools, crate::agent::tools::advertised())
}

fn with_local_tools(sid: &str, cwd: &Path, allow_tools: bool, tools: Value) -> Value {
    let mut params = json!({
        "sessionId": sid,
        "clientName": "rumi",
        "streaming": true,
        // 每次工具调用都来问。放行名单是数据目录里的 permissions.json。
        "requestPermission": true,
        "requestUserInput": false,
        "requestElicitation": false,
        "hooks": true,
        "workingDirectory": cwd.display().to_string(),
        "envValueMode": "direct",
        "infiniteSessions": {"enabled": false},
    });
    // 只广告当前策略放行的本地工具。批准开关仍是 requestPermission。
    if !allow_tools {
        params["availableTools"] = json!([]);
    } else if tools.as_array().is_some_and(|items| !items.is_empty()) {
        params["tools"] = tools;
    }
    params
}

impl Rpc {
    fn listen(&self, sid: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.events.lock().unwrap().insert(sid.to_string(), tx);
        rx
    }

    async fn call(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, String> {
        if method.starts_with("session.")
            && method != "session.create"
            && !params["sessionId"]
                .as_str()
                .is_some_and(|sid| !sid.trim().is_empty())
        {
            return Err(format!("Missing sessionId in {method}"));
        }
        if self.dead.load(Ordering::SeqCst) {
            return Err(self.cause());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) as i64;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _pending = PendingCall { rpc: self, id };
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            self.fail_all(&e);
            return Err(e);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => Err("llm 没有回应".into()),
        }
    }

    async fn write(self: &Arc<Self>, msg: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(&body);
        let rpc = Arc::clone(self);
        // A cancelled request must not leave half a frame in the shared stream.
        tokio::spawn(async move {
            let mut stdin = rpc.stdin.lock().await;
            let result = async {
                stdin.write_all(&frame).await.map_err(|e| e.to_string())?;
                stdin.flush().await.map_err(|e| e.to_string())
            }
            .await;
            if let Err(error) = &result {
                rpc.fail_all(error);
            }
            result
        })
        .await
        .map_err(|error| format!("llm 请求写入失败：{error}"))?
    }

    async fn pump(self: Arc<Self>, mut stdout: ChildStdout) -> Result<(), String> {
        let mut buf = Vec::new();
        loop {
            let msg = read_frame(&mut stdout, &mut buf).await?;
            self.dispatch(msg).await;
        }
    }

    async fn dispatch(self: &Arc<Self>, msg: Value) {
        if msg.get("method").is_none() {
            self.complete(msg);
            return;
        }
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(id) = msg.get("id").filter(|id| !id.is_null()) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            self.answer(id.clone(), &method, &params).await;
            return;
        }
        if method == "session.event" {
            self.on_event(msg.get("params").cloned().unwrap_or(Value::Null));
        }
    }

    fn complete(&self, msg: Value) {
        let Some(id) = msg.get("id").and_then(|id| id.as_i64()) else {
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            return;
        };
        if let Some(err) = msg.get("error") {
            let text = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("llm 出错");
            let _ = tx.send(Err(text.to_string()));
        } else {
            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
        }
    }

    async fn answer(self: &Arc<Self>, id: Value, method: &str, params: &Value) {
        let msg = match method {
            "permission.request" => {
                json!({"jsonrpc": "2.0", "id": id, "result": self.permission_decision(params, true)})
            }
            // 协议 v2。v3 走 external_tool.requested，见 on_event。
            "tool.call" => {
                let params = params.clone();
                let result = tokio::task::spawn_blocking(move || {
                    crate::agent::tools::tool_call_result(&params)
                })
                .await;
                let result = match result {
                    Ok(result) => result,
                    Err(error) => json!({"result":{"resultType":"failure",
                        "textResultForLlm":format!("本地工具执行失败：{error}")}}),
                };
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                })
            }
            "hooks.invoke" => {
                // SDK 无钩子输出时仍返回对象；null 会让 preToolUse 拒绝所有工具。
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            }
            "systemMessage.transform" => {
                json!({"jsonrpc": "2.0", "id": id, "result": {"sections": params["sections"]}})
            }
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported"}})
            }
        };
        if self.write(&msg).await.is_ok() && method == "tool.call" {
            self.publish_plan(params, &msg["result"]["result"]);
        }
    }

    fn on_event(self: &Arc<Self>, params: Value) {
        let Some(sid) = params
            .get("sessionId")
            .and_then(|s| s.as_str())
            .filter(|sid| !sid.trim().is_empty())
            .map(str::to_string)
        else {
            self.fail_all("Missing sessionId in session.event / tool bridge；不能安全关联会话");
            return;
        };
        let Some(ev) = params.get("event").cloned() else {
            return;
        };
        if !self.events.lock().unwrap().contains_key(&sid) {
            return;
        }
        if ev.get("type").and_then(|t| t.as_str()) == Some("permission.requested") {
            if let Some(request_id) = ev.get("data").and_then(|d| d.get("requestId")).cloned() {
                let result = self.permission_decision(&ev, false);
                let sid = sid.clone();
                let rpc = Arc::clone(self);
                tokio::spawn(async move {
                    let response = tokio::time::timeout(
                        Duration::from_secs(20),
                        rpc.call(
                            "session.permissions.handlePendingPermissionRequest",
                            json!({"sessionId": sid, "requestId": request_id, "result": result}),
                        ),
                    )
                    .await;
                    rpc.bridge_result(&sid, "permission bridge", response);
                });
            }
        }
        if ev.get("type").and_then(|t| t.as_str()) == Some("external_tool.requested") {
            let requested = ev.clone();
            let rpc = Arc::clone(self);
            let sid = sid.clone();
            tokio::spawn(async move {
                let tool_sid = sid.clone();
                let tool_request = requested.clone();
                let handled = tokio::task::spawn_blocking(move || {
                    crate::agent::tools::handle_event(&tool_sid, &tool_request)
                })
                .await;
                let handled = match handled {
                    Ok(handled) => handled,
                    Err(error) => {
                        rpc.bridge_error(&sid, &format!("本地工具执行失败：{error}"));
                        return;
                    }
                };
                let body = match handled {
                    Ok(Some(body)) => body,
                    Ok(None) => return,
                    Err(error) => {
                        rpc.bridge_error(&sid, &error);
                        return;
                    }
                };
                let result = body["result"].clone();
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    rpc.call("session.tools.handlePendingToolCall", body),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        let mut params = requested["data"].clone();
                        params["sessionId"] = Value::String(sid);
                        rpc.publish_plan(&params, &result);
                    }
                    response => {
                        rpc.bridge_result(&sid, "session.tools.handlePendingToolCall", response)
                    }
                }
            });
        }
        if let Some(tx) = self.events.lock().unwrap().get(&sid) {
            let _ = tx.send(ev);
        }
    }

    fn bridge_result(
        &self,
        sid: &str,
        method: &str,
        result: Result<Result<Value, String>, tokio::time::error::Elapsed>,
    ) {
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => self.bridge_error(sid, &format!("{method}: {error}")),
            Err(_) => self.bridge_error(sid, &format!("{method} 回传超时（20秒）；工具结果须核对")),
        }
    }

    fn bridge_error(&self, sid: &str, error: &str) {
        let reason = format!("LLM tool bridge 错误（sessionId={sid}）：{error}");
        crate::log_err_here(&reason);
        if let Some(tx) = self.events.lock().unwrap().get(sid) {
            let _ = tx.send(json!({"type":"session.error",
                    "data":{"message":technical_error(&reason)}}));
        }
    }
    fn publish_plan(&self, params: &Value, result: &Value) {
        if params["toolName"] != "rumi_plan" || result["resultType"] != "success" {
            return;
        }
        let Some(sid) = params["sessionId"].as_str() else {
            return;
        };
        if let Some(tx) = self.events.lock().unwrap().get(sid) {
            let _ = tx.send(json!({"type": "rumi.plan", "data": params["arguments"]}));
        }
    }

    /// `surface` 为真时，拒绝会推进当前会话的事件流，让这一轮以中文原因结束。
    /// 事件路径自己会把 `permission.requested` 送进同一条流，这里不再发第二次。
    fn permission_decision(&self, params: &Value, surface: bool) -> Value {
        let reply = crate::agent::perm::reply(&crate::agent::perm::load(crate::data_dir()), params);
        if surface {
            if let Some(message) = &reply.denial {
                self.emit_denial(params, message);
            }
        }
        reply.result
    }

    fn emit_denial(&self, params: &Value, message: &str) {
        let ev = json!({
            "type": "permission.denied",
            "data": {"message": message}
        });
        let sid = params
            .get("sessionId")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty());
        let guard = self.events.lock().unwrap();
        if let Some(sid) = sid {
            if let Some(tx) = guard.get(sid) {
                let _ = tx.send(ev);
                return;
            }
        }
        for tx in guard.values() {
            let _ = tx.send(ev.clone());
        }
    }

    fn cause(&self) -> String {
        let c = self.cause.lock().unwrap().clone();
        if c.is_empty() {
            "llm 连接断了".into()
        } else {
            c
        }
    }

    fn fail_all(&self, msg: &str) {
        if !self.dead.swap(true, Ordering::SeqCst) {
            *self.cause.lock().unwrap() = msg.to_string();
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, tx) in pending {
            let _ = tx.send(Err(self.cause()));
        }
        self.events.lock().unwrap().clear();
    }
}

async fn read_frame(r: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Result<Value, String> {
    loop {
        if let Some(msg) = take_frame(buf)? {
            return Ok(msg);
        }
        let mut tmp = [0u8; 8192];
        let n = r.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("stdout 已关闭".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 8 * 1024 * 1024 {
            return Err("llm 帧过大".into());
        }
    }
}

fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Value>, String> {
    let sep = b"\r\n\r\n";
    let Some(pos) = buf.windows(sep.len()).position(|w| w == sep) else {
        return Ok(None);
    };
    let len = content_length(&buf[..pos])?;
    let start = pos + sep.len();
    if buf.len() < start + len {
        return Ok(None);
    }
    let body = buf[start..start + len].to_vec();
    buf.drain(..start + len);
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn content_length(header: &[u8]) -> Result<usize, String> {
    for line in header.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() >= 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let s = std::str::from_utf8(&line[15..]).map_err(|e| e.to_string())?;
            return s
                .trim()
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string());
        }
    }
    Err("缺 Content-Length".into())
}

async fn tail_stderr(stderr: impl AsyncRead + Unpin, slot: Arc<Mutex<String>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut tail = slot.lock().unwrap();
        tail.push_str(&line);
        tail.push('\n');
        if tail.len() > 800 {
            let extra = tail.len() - 600;
            tail.drain(..extra);
        }
    }
}

fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(unix)]
    unsafe {
        // SAFETY: pid is the leader of a group we created with process_group(0).
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        kill(-(pid as i32), 9);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

pub fn which_bin() -> PathBuf {
    std::env::var_os("RUMI_LLM_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("llm"))
}

fn resolve_spawn_bin(bin: &Path) -> Result<PathBuf, String> {
    let configured = std::env::var_os("RUMI_LLM_BIN").map(PathBuf::from);
    if configured.as_deref() == Some(bin) {
        return resolve_configured_bin(bin);
    }
    if is_single_name(bin) {
        return resolve_single_name_with_fallback(bin).ok_or_else(|| {
            format!(
                "拉不起 llm：在 PATH、登录 shell 与常见安装位置中未找到 `{}`。已尝试：{}。请检查 PATH，或设置 RUMI_LLM_BIN 指向可执行文件。",
                bin.display(),
                attempted_locations(bin).join("；")
            )
        });
    }
    if is_executable_file(bin) {
        return Ok(bin.to_path_buf());
    }
    Err(format!(
        "拉不起 llm：找不到可执行文件 `{}`。请检查路径是否存在且可执行。",
        bin.display()
    ))
}

fn resolve_configured_bin(bin: &Path) -> Result<PathBuf, String> {
    if is_single_name(bin) {
        return resolve_single_name_with_fallback(bin).ok_or_else(|| {
            format!(
                "拉不起 llm：RUMI_LLM_BIN=`{}` 在 PATH、登录 shell 与常见安装位置中未找到可执行文件。已尝试：{}。请检查该变量或 PATH。",
                bin.display(),
                attempted_locations(bin).join("；")
            )
        });
    }
    if is_executable_file(bin) {
        return Ok(bin.to_path_buf());
    }
    Err(format!(
        "拉不起 llm：RUMI_LLM_BIN 指向的可执行文件不存在或不可执行：`{}`。请检查该路径，或移除该变量后使用 PATH 中的 llm。",
        bin.display()
    ))
}

fn is_single_name(path: &Path) -> bool {
    path.components().count() == 1
}

fn find_in_path(name: &Path) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            if candidate.extension().is_none() {
                if let Some(exts) = std::env::var_os("PATHEXT") {
                    for ext in exts.to_string_lossy().split(';') {
                        let ext = ext.trim();
                        if ext.is_empty() {
                            continue;
                        }
                        let with_ext = candidate.with_extension(ext.trim_start_matches('.'));
                        if is_executable_file(&with_ext) {
                            return Some(with_ext);
                        }
                    }
                }
            }
        }
    }
    None
}

fn resolve_single_name_with_fallback(name: &Path) -> Option<PathBuf> {
    if let Some(path) = find_in_path(name) {
        return Some(path);
    }
    if let Some(path) = cached_single_name_bin(name) {
        return Some(path);
    }
    if let Some(path) = find_in_login_shell(name) {
        remember_single_name_bin(name, &path);
        return Some(path);
    }
    if let Some(path) = find_in_common_locations(name) {
        remember_single_name_bin(name, &path);
        return Some(path);
    }
    None
}

fn attempted_locations(name: &Path) -> Vec<String> {
    let mut tried = vec!["PATH".to_string()];
    match std::env::var_os("SHELL") {
        Some(shell) if !shell.is_empty() => {
            let quoted = shell_quote(&name.to_string_lossy());
            tried.push(format!(
                "{} -lc \"command -v -- {}\"",
                PathBuf::from(shell).display(),
                quoted
            ));
        }
        _ => tried.push("登录 shell（SHELL 未设置）".to_string()),
    }
    tried.extend(
        common_bin_dirs()
            .into_iter()
            .map(|dir| dir.join(name).display().to_string()),
    );
    tried
}

fn find_in_login_shell(name: &Path) -> Option<PathBuf> {
    let shell = std::env::var_os("SHELL")?;
    if shell.is_empty() {
        return None;
    }
    let command = format!("command -v -- {}", shell_quote(&name.to_string_lossy()));
    let out = std::process::Command::new(shell)
        .arg("-lc")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| !line.trim().is_empty())?
        .trim()
        .to_string();
    let path = PathBuf::from(line);
    is_executable_file(&path).then_some(path)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn common_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let profile = PathBuf::from(profile);
            dirs.push(
                profile
                    .join("AppData")
                    .join("Local")
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links"),
            );
            dirs.push(profile.join("scoop").join("shims"));
        }
    }
    let mut uniq = Vec::new();
    for dir in dirs {
        if !uniq.contains(&dir) {
            uniq.push(dir);
        }
    }
    uniq
}

fn find_in_common_locations(name: &Path) -> Option<PathBuf> {
    for dir in common_bin_dirs() {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn single_name_bin_cache() -> &'static Mutex<HashMap<std::ffi::OsString, PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<std::ffi::OsString, PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_single_name_bin(name: &Path) -> Option<PathBuf> {
    let cached = single_name_bin_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(name.as_os_str()).cloned())?;
    is_executable_file(&cached).then_some(cached)
}

fn remember_single_name_bin(name: &Path, path: &Path) {
    if let Ok(mut cache) = single_name_bin_cache().lock() {
        cache.insert(name.as_os_str().to_os_string(), path.to_path_buf());
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn session_id() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        let n = rumi_core::protocol::now_ms();
        b[..8].copy_from_slice(&n.to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_status_includes_safe_name_without_exposing_arguments() {
        let data = json!({
            "toolName":"view",
            "arguments":{"path":"src/main.rs","description":"PRIVATE_ARGUMENT"}
        });
        let run = tool_run(Some(&data));
        let status = tool_status(&run, None, tool_step(Some(&data)));
        assert!(status.contains("view"), "{status}");
        assert!(!status.contains("PRIVATE_ARGUMENT"));
        assert_eq!(tool_wait_name(Some(&data)), "view");
        let unsafe_name = json!({"toolName":"bad\nPRIVATE_ARGUMENT"});
        assert_eq!(tool_wait_name(Some(&unsafe_name)), "工具");
        assert!(!tool_status(
            &tool_run(Some(&unsafe_name)),
            None,
            tool_step(Some(&unsafe_name))
        )
        .contains("PRIVATE_ARGUMENT"));
    }

    struct Stop(PathBuf);

    impl Drop for Stop {
        fn drop(&mut self) {
            stop_bin(&self.0);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn mock_bin_returns_pong() {
        mock_turn(false, false).await;
    }

    #[test]
    fn turn_params_chat_respects_allow_tools_flag() {
        let cwd = std::env::current_dir().unwrap();
        let mut opts = Opts {
            bin: PathBuf::from("fictional"),
            cwd,
            prompt: "hello".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: true,
            mcp_config: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let enabled = turn_params("fictional-session", &opts);
        assert!(enabled.get("availableTools").is_none());
        opts.allow_tools = false;
        let disabled = turn_params("fictional-session", &opts);
        assert_eq!(disabled["availableTools"], json!([]));
    }

    #[tokio::test]
    async fn manual_continue_llm_resumes_exact_session_never_creates_or_deletes() {
        let dir = crate::test_util::scratch();
        let path = dir.join("fictional-llm.js");
        let script = format!(
            "{}{}",
            test_node_shebang(),
            r#"
const fs = require("fs");
let buf = Buffer.alloc(0), sid = null;
function emit(obj) {
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`); fs.writeSync(1, body);
}
function handle(msg) {
  const reply = (result) => emit({jsonrpc:"2.0", id:msg.id, result});
  if (msg.method === "ping") return reply({message:"pong"});
  if (msg.method === "session.create" || msg.method === "session.delete")
    throw new Error("must not create or delete original session");
  if (msg.method === "session.resume") {
    sid = msg.params.sessionId;
    if (sid !== "fictional-original-session") throw new Error("wrong session");
    return reply({sessionId:sid});
  }
  if (msg.method === "session.send") {
    if (msg.params.sessionId !== sid || !msg.params.prompt.includes("fictional previous")
        || !msg.params.prompt.includes("fictional input")) throw new Error("wrong prompt");
    reply({messageId:"fictional-message"});
    for (const [type,data] of [["assistant.message",{content:"fictional conclusion"}],["session.idle",{}]])
      emit({jsonrpc:"2.0",method:"session.event",params:{sessionId:sid,event:{type,data}}});
    return;
  }
  reply({});
}
process.stdin.on("data", c => {
  buf = Buffer.concat([buf,c]);
  for (;;) {
    const sep = buf.indexOf("\r\n\r\n"); if (sep < 0) break;
    const len = Number(/content-length:\s*(\d+)/i.exec(buf.subarray(0,sep).toString())[1]);
    if (buf.length < sep+4+len) break;
    const msg = JSON.parse(buf.subarray(sep+4,sep+4+len)); buf = buf.subarray(sep+4+len); handle(msg);
  }
});
"#
        );
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let engine = Engine::spawn(&path, true, None, 0, Some(&dir), None)
            .await
            .unwrap();
        let opts = Opts {
            bin: path,
            cwd: dir.clone(),
            prompt: "上一轮结论：fictional previous\n用户这句：fictional input".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "continue",
            allow_tools: true,
            mcp_config: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel, mut cancelled) = watch::channel(false);
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            engine.turn_session(
                &opts,
                &tx,
                &mut cancelled,
                TurnBudget::default(),
                Instant::now(),
                Some("fictional-original-session"),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.contains("fictional conclusion"));
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event,
            Ev::ToolEvent { action, target, .. } if action == "llm_session" && target == "fictional-original-session")));
        engine.kill();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn many_tool_steps_finish_in_one_execution() {
        let dir = crate::test_util::scratch();
        let path = dir.join("fictional-llm.js");
        let script = format!(
            "{}{}",
            test_node_shebang(),
            r#"
const fs = require("fs");
let buf = Buffer.alloc(0), sid = null, sent = 0;
function emit(obj) {
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`); fs.writeSync(1, body);
}
function handle(msg) {
  const reply = (result) => emit({jsonrpc:"2.0", id:msg.id, result});
  if (msg.method === "ping") return reply({message:"pong"});
  if (msg.method === "session.create") {
    sid = msg.params.sessionId;
    return reply({sessionId:sid});
  }
  if (msg.method === "session.send") {
    sent += 1;
    if (sent !== 1) throw new Error("task must stay in one execution");
    reply({messageId:"fictional-message"});
    const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
    for (const id of ["fictional-read", "fictional-edit", "fictional-check"]) {
      ev("tool.execution_start", {toolCallId:id, toolName:"view", arguments:{path:"fictional.txt"}});
      ev("tool.execution_complete", {toolCallId:id, toolName:"view", success:true});
    }
    ev("assistant.message", {content:"虚构结论：三步都在这一次执行里完成。\nRUMI_LOOP {\"kind\":\"task\",\"decision\":\"done\"}"});
    ev("session.idle", {});
    return;
  }
  reply({});
}
process.stdin.on("data", c => {
  buf = Buffer.concat([buf,c]);
  for (;;) {
    const sep = buf.indexOf("\r\n\r\n"); if (sep < 0) break;
    const len = Number(/content-length:\s*(\d+)/i.exec(buf.subarray(0,sep).toString())[1]);
    if (buf.length < sep+4+len) break;
    const msg = JSON.parse(buf.subarray(sep+4,sep+4+len)); buf = buf.subarray(sep+4+len); handle(msg);
  }
});
"#
        );
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let engine = Engine::spawn(&path, true, None, 0, Some(&dir), None)
            .await
            .unwrap();
        let opts = Opts {
            bin: path,
            cwd: dir.clone(),
            prompt: "finish the fictional widget".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "task",
            allow_tools: true,
            mcp_config: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let (tx, mut rx) = mpsc::channel(64);
        let (_cancel, mut cancelled) = watch::channel(false);
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            engine.turn_session(
                &opts,
                &tx,
                &mut cancelled,
                TurnBudget::default(),
                Instant::now(),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.contains("虚构结论：三步都在这一次执行里完成。"));
        assert!(!result.contains('轮'));
        let mut tools = 0;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, Ev::ToolEvent { result, .. } if result == "过") {
                tools += 1;
            }
        }
        assert_eq!(tools, 3);
        engine.kill();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn mock_bin_receives_image_blob_attachments() {
        mock_turn(true, false).await;
    }

    async fn mock_turn(with_images: bool, compact_mode: bool) {
        let path = crate::test_util::scratch().join("fiction-mock.js");
        let _stop = Stop(path.clone());
        let shebang = test_node_shebang();
        let script = format!(
            "{shebang}{}",
            r#"const fs = require("fs");
let buf = Buffer.alloc(0);
let sid = null;
let readOnly = false;
function emit(obj) {
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${body.length}\r\n\r\n`);
  fs.writeSync(1, body);
}
function take() {
  const sep = buf.indexOf("\r\n\r\n");
  if (sep < 0) return null;
  const head = buf.slice(0, sep).toString();
  const m = /content-length:\s*(\d+)/i.exec(head);
  if (!m) return null;
  const n = Number(m[1]);
  const start = sep + 4;
  if (buf.length < start + n) return null;
  const body = JSON.parse(buf.slice(start, start + n).toString());
  buf = buf.slice(start + n);
  return body;
}
function onMsg(msg) {
  const method = msg.method;
  const id = msg.id;
  if (id === 9001) {
    const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
    const kind = msg.result && msg.result.kind;
    if (kind !== "approve-once") {
      ev("session.error", {message:"权限答复不是 approve-once"});
      ev("session.idle", {});
      return;
    }
    ev("assistant.message_delta", {deltaContent:"pong"});
    ev("assistant.message", {content:"pong"});
    ev("session.idle", {});
    return;
  }
  if (method === "ping") {
    emit({jsonrpc:"2.0", id, result:{message:"pong: rumi", protocolVersion:3}});
  } else if (method === "session.create") {
    sid = msg.params.sessionId;
    readOnly = Array.isArray(msg.params.availableTools) &&
      msg.params.availableTools.length === 0 && msg.params.tools === undefined;
    emit({jsonrpc:"2.0", id, result:{sessionId:sid}});
  } else if (method === "session.send") {
    if (msg.params.prompt.startsWith("你是上下文压缩器")) {
      if (!readOnly) {
        emit({jsonrpc:"2.0", id, error:{code:-1, message:"compact tools were not disabled"}});
        return;
      }
      const ev = (type, data) => emit({jsonrpc:"2.0", method:"session.event", params:{sessionId:sid, event:{type, data}}});
      emit({jsonrpc:"2.0", id, result:{messageId:"compact"}});
      ev("assistant.message", {content:"已验证；".repeat(700) + "登录修复：待复现；验收登录测试"});
      ev("session.idle", {});
      return;
    }
    const attachments = msg.params.attachments;
    if (msg.params.prompt === "describe") {
      const ok = attachments?.length === 2 && attachments.every((a, i) =>
        a.type === "blob" && a.mimeType === "image/png" &&
        a.displayName === `clipboard-${i + 1}.png` &&
        a.data === "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=");
      if (!ok) {
        emit({jsonrpc:"2.0", id, error:{code:-32602, message:"invalid image attachments"}});
        return;
      }
    } else if (attachments !== undefined) {
      emit({jsonrpc:"2.0", id, error:{code:-32602, message:"text-only turn included attachments"}});
      return;
    }
    emit({jsonrpc:"2.0", id, result:{messageId:"m1"}});
    emit({jsonrpc:"2.0", method:"session.event", params:{
      sessionId:sid, event:{type:"user.message", data:{content:msg.params.prompt}}
    }});
    emit({jsonrpc:"2.0", id:9001, method:"permission.request", params:{}});
  } else if (id !== undefined) {
    emit({jsonrpc:"2.0", id, result:{success:true}});
  }
}
process.stdin.on("data", (c) => {
  buf = Buffer.concat([buf, c]);
  for (;;) {
    const msg = take();
    if (!msg) break;
    onMsg(msg);
  }
});
process.stdin.on("end", () => process.exit(0));
"#
        );
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        if compact_mode {
            let prompt = crate::agent::compact::prompt(
                "",
                &[
                    Line {
                        from: "alice".into(),
                        text: "你好".into(),
                    },
                    Line {
                        from: "alice".into(),
                        text: "修复登录；验收登录测试".into(),
                    },
                    Line {
                        from: "alice".into(),
                        text: "修复登录；仍待复现".into(),
                    },
                ],
                &json!([]),
            )
            .unwrap();
            let summary = tokio::time::timeout(
                Duration::from_secs(8),
                compact(path.clone(), path.parent().unwrap().to_path_buf(), prompt),
            )
            .await
            .expect("compact mock 超时")
            .unwrap();
            assert_eq!(
                summary,
                format!("{}登录修复：待复现；验收登录测试", "已验证；".repeat(700))
            );
            return;
        }
        let (tx, mut rx) = mpsc::channel(8);
        let (_ctx, crx) = watch::channel(false);
        let dir = crate::test_util::scratch();
        let prompt = if with_images { "describe" } else { "hi" };
        let opts = Opts {
            bin: path.clone(),
            cwd: path.parent().unwrap().to_path_buf(),
            prompt: prompt.into(),
            images: if with_images {
                vec![Image {
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
                    mime_type: "image/png".into(),
                }; 2]
            } else {
                Vec::new()
            },
            prompt_log: None,
            kind: "test",
            allow_tools: true,
            mcp_config: None,
            rec: crate::agent::archive::open_turn(&dir, "mock-turn", "alice", "task"),
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let run = tokio::spawn(async move { run(opts, tx, crx).await });
        let saw = tokio::time::timeout(Duration::from_secs(8), async {
            let mut saw = false;
            while let Some(ev) = rx.recv().await {
                if matches!(ev, Ev::Delta(s) if s == "pong") {
                    saw = true;
                }
            }
            let text = run.await.unwrap().unwrap();
            (saw, text)
        })
        .await
        .expect("mock 超时");
        assert!(saw.0);
        assert_eq!(saw.1, "pong");
        let path = std::fs::read_dir(dir.join("log/t"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let log = std::fs::read_to_string(path).unwrap();
        assert!(log.contains(&format!("\n--- prompt test\n{prompt}\n")));
        assert!(!log.contains("\"type\":\"assistant.message_delta\""));
        let events: Vec<Value> = log
            .split("\n--- events\n")
            .skip(1)
            .flat_map(|section| section.split("\n--- ").next().unwrap().lines())
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(events.iter().any(
            |event| event["type"] == "assistant.message" && event["data"]["content"] == "pong"
        ));
        let user = events
            .iter()
            .find(|event| event["type"] == "user.message")
            .unwrap();
        assert!(user["rumi_prompt"]["sha256"].is_string());
        assert!(user.get("data").is_none());
        assert!(!dir.join("log/out").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn test_node_shebang() -> String {
        let node = std::env::var_os("RUMI_TEST_NODE_BIN")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                [
                    "/usr/local/bin/node",
                    "/opt/homebrew/bin/node",
                    "/usr/bin/node",
                    "/bin/node",
                ]
                .iter()
                .map(Path::new)
                .find(|path| path.is_file())
                .map(Path::to_path_buf)
            });
        match node {
            Some(path) => format!("#!{}\n", path.display()),
            None => "#!/usr/bin/env node\n".to_string(),
        }
    }

    fn write_mock(body: &str) -> PathBuf {
        let path = crate::test_util::scratch().join("fiction-voice.js");
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&path).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        path
    }

    fn ping_script(after: &str) -> String {
        rpc_script(after, "")
    }

    fn rpc_script(after: &str, requests: &str) -> String {
        let shebang = test_node_shebang();
        format!(
            r#"{shebang}const fs = require("fs");
let buf = Buffer.alloc(0);
function emit(obj) {{
  const body = Buffer.from(JSON.stringify(obj));
  fs.writeSync(1, `Content-Length: ${{body.length}}\r\n\r\n`);
  fs.writeSync(1, body);
}}
function take() {{
  const sep = buf.indexOf("\r\n\r\n");
  if (sep < 0) return null;
  const head = buf.slice(0, sep).toString();
  const m = /content-length:\s*(\d+)/i.exec(head);
  if (!m) return null;
  const n = Number(m[1]);
  const start = sep + 4;
  if (buf.length < start + n) return null;
  const body = JSON.parse(buf.slice(start, start + n).toString());
  buf = buf.slice(start + n);
  return body;
}}
process.stdin.on("data", (c) => {{
  buf = Buffer.concat([buf, c]);
  for (;;) {{
    const msg = take();
    if (!msg) break;
    if (msg.method === "ping") {{
      {after}
    }} {requests} else if (msg.id !== undefined) {{
      emit({{jsonrpc:"2.0", id: msg.id, result:{{success:true}}}});
    }}
  }}
}});
process.stdin.on("end", () => process.exit(0));
"#,
            shebang = shebang
        )
    }

    fn budget_opts(bin: &Path, cwd: &Path, prompt: &str) -> Opts {
        Opts {
            bin: bin.to_path_buf(),
            cwd: cwd.to_path_buf(),
            prompt: prompt.into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "test",
            allow_tools: true,
            mcp_config: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        }
    }

    async fn serve_gateway_once(status: u16, body: &str) -> String {
        serve_gateway_once_with_headers(status, body, &[]).await
    }

    async fn serve_gateway_once_with_headers(
        status: u16,
        body: &str,
        headers: &[(&str, &str)],
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_string();
        let response_headers = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 32 * 1024];
            let mut read = 0usize;
            loop {
                let n = stream.read(&mut buf[read..]).await.unwrap();
                if n == 0 {
                    break;
                }
                read += n;
                if let Some(cut) = std::str::from_utf8(&buf[..read])
                    .ok()
                    .and_then(|head| head.find("\r\n\r\n"))
                {
                    let headers = &buf[..cut];
                    let header_text = String::from_utf8_lossy(headers).to_ascii_lowercase();
                    let content_length = header_text
                        .split("\r\n")
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let needed = cut + 4 + content_length;
                    while read < needed {
                        let n = stream.read(&mut buf[read..]).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        read += n;
                    }
                    break;
                }
            }
            let reason = if status == 200 { "OK" } else { "ERR" };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{response_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
                response_headers = response_headers,
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        format!("http://{addr}/v1/chat/completions")
    }

    #[tokio::test]
    async fn gateway_turn_archives_prompt_result_error_and_timing() {
        fn turn_file(dir: &Path, id: &str) -> PathBuf {
            std::fs::read_dir(dir.join("log/t"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == id || name.ends_with(&format!("-{id}")))
                })
                .unwrap()
        }
        let dir = crate::test_util::scratch();
        let key_file = dir.join("llm.key");
        std::fs::write(&key_file, "fictional-key").unwrap();
        let url = serve_gateway_once_with_headers(
            200,
            r#"{"choices":[{"message":{"content":"回复 token=fictional123\nAuthorization: Bearer fictional"}}]}"#,
            &[("x-request-id", "fictional-req-1")],
        )
        .await;
        let config = ChatConfig {
            url,
            model: "fictional-model".into(),
            key_file: key_file.to_string_lossy().into_owned(),
            ..ChatConfig::default()
        };
        let rec =
            crate::agent::archive::open_turn(&dir, "gw-success", "alice", "虚构用户提问").unwrap();
        let opts = Opts {
            bin: dir.join("fictional"),
            cwd: dir.clone(),
            prompt: "请回答\nAuthorization: Bearer fictional\napi_key=fictional-key".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: Some(rec),
            source_device: "fictional-studio".into(),
            source_role: "runner".into(),
            source_job_id: Some("fictional-job-1".into()),
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let (tx, _rx) = mpsc::channel(4);
        let (_cancel, mut cancel) = watch::channel(false);
        let answer = run_gateway_turn(&opts, &tx, &mut cancel, &config)
            .await
            .unwrap();
        assert_eq!(
            answer,
            "回复 token=fictional123\nAuthorization: Bearer fictional"
        );
        let log = std::fs::read_to_string(turn_file(&dir, "gw-success")).unwrap();
        assert!(log.contains("虚构用户提问"));
        assert!(log.contains("--- prompt chat"));
        assert!(log.contains("--- http"));
        assert!(log.contains("--- result"));
        assert!(log.contains("--- timing"));
        assert!(log.contains("\"status\":200"));
        assert!(log.contains("\"request_id\":\"fictional-req-1\""));
        assert!(log.contains("\"host\":\"127.0.0.1\""));
        assert!(log.contains("\"path\":\"/v1/chat/completions\""));
        assert!(log.contains("Authorization: [REDACTED]"));
        assert!(!log.contains("fictional-key"));
        assert!(!log.contains("Bearer fictional"));
        assert!(log.contains("\"success\":true"));

        let fail_dir = crate::test_util::scratch();
        let fail_key = fail_dir.join("llm.key");
        std::fs::write(&fail_key, "fictional-key").unwrap();
        let fail_url = serve_gateway_once_with_headers(
            500,
            r#"{"error":"boom\ntoken=fictional-token\napi_key=fictional-key\nAuthorization: Bearer fictional\nCookie: fictional-cookie"}"#,
            &[("request-id", "fictional-fail-req")],
        )
        .await;
        let fail_config = ChatConfig {
            url: fail_url,
            model: "fictional-model".into(),
            key_file: fail_key.to_string_lossy().into_owned(),
            ..ChatConfig::default()
        };
        let fail_opts = Opts {
            bin: fail_dir.join("fictional"),
            cwd: fail_dir.clone(),
            prompt: "失败测试 token=fictional\nCookie: fictional-cookie".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: crate::agent::archive::open_turn(&fail_dir, "gw-fail", "alice", "失败问题"),
            source_device: "fictional-studio".into(),
            source_role: "runner".into(),
            source_job_id: Some("fictional-job-fail".into()),
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let err = run_gateway_turn(&fail_opts, &tx, &mut cancel, &fail_config)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(err.contains("（设备 fictional-studio）"), "{err}");
        let fail_log = std::fs::read_to_string(turn_file(&fail_dir, "gw-fail")).unwrap();
        assert!(fail_log.contains("--- prompt chat"));
        assert!(fail_log.contains("--- http"));
        assert!(fail_log.contains("--- error"));
        assert!(fail_log.contains("--- timing"));
        assert!(fail_log.contains("\"success\":false"));
        assert!(fail_log.contains("\"status\":500"));
        assert!(fail_log.contains("\"request_id\":\"fictional-fail-req\""));
        assert!(fail_log.contains("\"truncated\":false"));
        assert!(!fail_log.contains("token=fictional"));
        assert!(!fail_log.contains("token=fictional-token"));
        assert!(!fail_log.contains("Bearer fictional"));
        assert!(!fail_log.contains("api_key=fictional-key"));
        assert!(fail_log.contains("Cookie: [REDACTED]"));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(fail_dir).unwrap();
    }

    async fn serve_plain_once(body: &str) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn gateway_turn_reports_device_reason_and_public_ip() {
        fn turn_file(dir: &Path, id: &str) -> PathBuf {
            std::fs::read_dir(dir.join("log/t"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == id || name.ends_with(&format!("-{id}")))
                })
                .unwrap()
        }
        crate::agent::local_model::clear_public_ip_probe_cache();
        let dir = crate::test_util::scratch();
        let key_file = dir.join("llm.key");
        std::fs::write(&key_file, "fictional-key").unwrap();
        let probe = serve_plain_once("203.0.113.10").await;
        let url = serve_gateway_once_with_headers(
            403,
            r#"{"message":"Your IP address is not allowed"}"#,
            &[("x-request-id", "fictional-req-403")],
        )
        .await;
        let config = ChatConfig {
            url,
            model: "fictional-model".into(),
            key_file: key_file.to_string_lossy().into_owned(),
            failure_public_ip_probe_url: probe,
            ..ChatConfig::default()
        };
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let rec = crate::agent::archive::open_turn(&dir, "gw-403", "alice", "提问").unwrap();
        let opts = Opts {
            bin: dir.join("fictional"),
            cwd: dir.clone(),
            prompt: "你好".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: Some(rec),
            source_device: "fictional-studio".into(),
            source_role: "runner".into(),
            source_job_id: Some("fictional-job-403".into()),
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: Some(slot.clone()),
            tool_auth: None,
        };
        let (tx, _rx) = mpsc::channel(4);
        let (_cancel, mut cancel) = watch::channel(false);
        let err = run_gateway_turn(&opts, &tx, &mut cancel, &config)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "LLM 网关返回 HTTP 403（设备 fictional-studio）：Your IP address is not allowed"
        );
        assert!(!err.contains("http://"));
        assert!(!err.contains("fictional-key"));
        let log = std::fs::read_to_string(turn_file(&dir, "gw-403")).unwrap();
        assert!(log.contains("\"status\":403"));
        assert!(log.contains("\"request_id\":\"fictional-req-403\""));
        assert!(log.contains("\"no_proxy\":true"));
        assert!(log.contains("Your IP address is not allowed"));
        let public_ip = if log.contains("\"public_ip\":\"203.0.113.10\"") {
            "203.0.113.10"
        } else {
            assert!(log.contains("\"public_ip\":\"未知\""));
            "未知"
        };
        let diag = slot.lock().unwrap().clone().expect("diag");
        assert_eq!(diag.device, "fictional-studio");
        assert_eq!(diag.role, "runner");
        assert_eq!(diag.status, Some(403));
        assert_eq!(diag.reason, "Your IP address is not allowed");
        assert_eq!(diag.public_ip, public_ip);
        assert_eq!(diag.request_id, "fictional-req-403");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn gateway_turn_disabled_public_ip_probe_records_unknown() {
        fn turn_file(dir: &Path, id: &str) -> PathBuf {
            std::fs::read_dir(dir.join("log/t"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == id || name.ends_with(&format!("-{id}")))
                })
                .unwrap()
        }
        let dir = crate::test_util::scratch();
        let key_file = dir.join("llm.key");
        std::fs::write(&key_file, "fictional-key").unwrap();
        let url = serve_gateway_once(403, r#"{"message":"denied"}"#).await;
        let config = ChatConfig {
            url,
            model: "fictional-model".into(),
            key_file: key_file.to_string_lossy().into_owned(),
            failure_public_ip_probe_url: String::new(),
            ..ChatConfig::default()
        };
        let rec = crate::agent::archive::open_turn(&dir, "gw-off", "alice", "提问").unwrap();
        let opts = Opts {
            bin: dir.join("fictional"),
            cwd: dir.clone(),
            prompt: "你好".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: Some(rec),
            source_device: "fictional-studio".into(),
            source_role: "hub".into(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let (tx, _rx) = mpsc::channel(4);
        let (_cancel, mut cancel) = watch::channel(false);
        let err = run_gateway_turn(&opts, &tx, &mut cancel, &config)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 403"), "{err}");
        let log = std::fs::read_to_string(turn_file(&dir, "gw-off")).unwrap();
        assert!(log.contains("\"public_ip\":\"未知\""));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn gateway_turn_failure_body_is_capped_to_2kb_and_marked_truncated() {
        fn turn_file(dir: &Path, id: &str) -> PathBuf {
            std::fs::read_dir(dir.join("log/t"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == id || name.ends_with(&format!("-{id}")))
                })
                .unwrap()
        }
        let dir = crate::test_util::scratch();
        let key_file = dir.join("llm.key");
        std::fs::write(&key_file, "fictional-key").unwrap();
        let long = "x".repeat(crate::agent::local_model::HTTP_FAILURE_BODY_PREVIEW_BYTES + 300);
        let body = format!(r#"{{"error":"{long}"}}"#);
        let url = serve_gateway_once(500, &body).await;
        let config = ChatConfig {
            url,
            model: "fictional-model".into(),
            key_file: key_file.to_string_lossy().into_owned(),
            ..ChatConfig::default()
        };
        let opts = Opts {
            bin: dir.join("fictional"),
            cwd: dir.clone(),
            prompt: "失败问题".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: crate::agent::archive::open_turn(&dir, "gw-trunc", "alice", "失败问题"),
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            tool_auth: None,
        };
        let (tx, _rx) = mpsc::channel(4);
        let (_cancel, mut cancel) = watch::channel(false);
        let _ = run_gateway_turn(&opts, &tx, &mut cancel, &config).await;
        let log = std::fs::read_to_string(turn_file(&dir, "gw-trunc")).unwrap();
        assert!(log.contains("\"truncated\":true"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn gateway_turn_caps_active_and_archive_logs() {
        fn write_file(path: &Path, size: usize) {
            std::fs::write(path, "z".repeat(size)).unwrap();
        }
        fn total_size(dir: &Path) -> u64 {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| entry.metadata().ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len())
                .sum()
        }
        let dir = crate::test_util::scratch();
        let active_dir = dir.join("log/t");
        let archive_dir = dir.join("log/t-archive");
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&archive_dir).unwrap();
        write_file(&active_dir.join("00000000000000000001-old-1"), 80);
        write_file(&active_dir.join("00000000000000000002-old-2"), 80);
        write_file(&archive_dir.join("00000000000000000000-archive.gz"), 80);
        let rec = crate::agent::archive::open_turn(&dir, "gw-cap", "alice", "问题").unwrap();

        crate::agent::archive::enforce_turn_log_cap(
            &dir,
            Some(rec.turn_path()),
            crate::agent::archive::TurnLogCap {
                active_max_bytes: 120,
                archive_max_bytes: 120,
            },
        )
        .unwrap();

        let archived: Vec<PathBuf> = std::fs::read_dir(&archive_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(!archived.is_empty());
        assert!(archived.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("old-1") || name.contains("old-2"))
        }));
        let active_files: Vec<PathBuf> = std::fs::read_dir(&active_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(active_files.iter().any(|path| path == rec.turn_path()));
        assert!(total_size(&archive_dir) <= 120);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_failures_are_archived_without_sending_tasks() {
        let dir = crate::test_util::scratch();
        let requests = dir.join("requests.log");
        let script = ping_script(
            r#"emit({jsonrpc:"2.0", id:msg.id, error:{code:-1, message:"not ready"}});"#,
        )
        .replace(
            "if (!msg) break;",
            &format!("if (!msg) break;\nfs.appendFileSync({requests:?}, msg.method + \"\\n\");"),
        );
        let bin = write_mock(&script);
        let (tx, _rx) = mpsc::channel(32);
        for kind in ["main", "side", "voice"] {
            let cwd = dir.join(kind);
            std::fs::create_dir_all(&cwd).unwrap();
            let mut opts = budget_opts(&bin, &cwd, "hey");
            opts.rec =
                Some(crate::agent::archive::open_turn(&cwd, "startup", "alice", "hey").unwrap());
            let (_stop, cancel) = watch::channel(false);
            let error = tokio::time::timeout(Duration::from_secs(5), async {
                match kind {
                    "main" => run(opts, tx.clone(), cancel).await,
                    "side" => run_side(opts, tx.clone(), cancel).await,
                    _ => run_voice("startup-test", opts, tx.clone(), cancel).await,
                }
            })
            .await
            .unwrap()
            .unwrap_err();
            assert!(error.starts_with(STARTUP_FAILED), "{error}");
            assert!(error.contains("not ready"), "{error}");
            let path = std::fs::read_dir(cwd.join("log/t"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let log = std::fs::read_to_string(path).unwrap();
            assert!(log.contains(&format!("--- error\n{error}\n")));
            assert!(log.contains("--- prompt test\nhey\n"));
            assert!(log.contains("--- timing\n"));
            assert!(log.contains("\"success\":false"));
            assert!(!log.contains("--- events\n"));
            let preflight: Value = serde_json::from_str(
                log.split("--- preflight\n")
                    .nth(1)
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(preflight["stage"], "startup");
            assert_eq!(preflight["task_sent"], false);
            assert!(preflight["elapsed_ms"].is_u64());
        }
        assert_eq!(
            std::fs::read_to_string(requests).unwrap(),
            "ping\nping\nping\n"
        );
        std::fs::remove_file(bin).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
