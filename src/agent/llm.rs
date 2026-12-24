//! Rumi agent 回合入口：选择模型网关或 headless JSON-RPC 命令，统一输出回合事件。
//! Hub 任务派单不在此处；网关配置和 HTTP 请求由 `model_gateway` 管理。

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

use crate::agent::model_gateway::{
    self, chat_completion_with_http, clip_reason, extract_failure_reason, probe_public_ip,
    ChatConfig, GatewayHttpError, HttpErrorKind, HttpRecord, ModelError, GATEWAY_REASON_HUB_CHARS,
    GATEWAY_REASON_USER_CHARS, UNKNOWN_PUBLIC_IP,
};
use crate::agent::tools::task_read;
use crate::process_util::{is_executable_file, shell_quote};
use crate::security::log_redaction::gateway_log;
use rumi_core::protocol::{validate_images, Image, Line, Scope, STOPPED};

pub(crate) const STARTUP_FAILED: &str = "llm 未就绪，任务未发送：";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    /// Live indicator. The room shows this on the spinner, not as a chat line.
    Status(String),
    Delta(String),
    Replace(String),
    /// 已确认还会继续工作的公开说明；不是草稿、推理或工具日志。
    Milestone(String),
    /// User-facing prose from a tool-calling completion, separate from reasoning and the final reply.
    SessionProgress(String),
    /// 固定词表的公开工具状态；不携带参数、输出或推理。
    Activity(String),
    /// 这一轮的执行侧统计：工具调用数与耗时。会话 lane 的判据用它，不用秒数。
    TurnStats(rumi_core::protocol::TurnStats),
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
}

#[derive(Debug, Default)]
struct Acc {
    streamed: String,
    answer: String,
    status: String,
    pending_note: Option<String>,
    err: Option<String>,
    /// 这一轮有工具被权限名单拒绝。有字时任务以这句中文失败。
    denied: Option<String>,
    tools: HashMap<String, ToolRun>,
    saw_tools: bool,
    changes: Vec<String>,
    report_root: Option<PathBuf>,
}

#[derive(Debug)]
struct ToolRun {
    label: String,
    /// 标签来自适配器结构化展示字段，而非内核启发式。
    custom: bool,
    receipt: Option<(String, String)>,
    name: Option<String>,
    keyword: Option<String>,
    path: Option<String>,
    /// 步骤回执用的原始工具名与关键参数（命令/路径/搜索词），不做中文动作归类。
    raw: Option<(String, String)>,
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
        if content.is_some_and(|text| !text.trim().is_empty()) {
            self.first_text.get_or_insert(now - self.started);
        }
        let id = str_field(data, "toolCallId");
        match event.get("type").and_then(Value::as_str) {
            Some("tool.execution_start" | "external_tool.requested") => {
                if !self.active.contains_key(&id) {
                    self.tool_calls += 1;
                    let name = safe_tool_name(&tool_name(data)).unwrap_or_else(|| "工具".into());
                    self.active.insert(id, (now, name));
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
    reason.to_string()
}

pub struct Opts {
    pub bin: PathBuf,
    pub(crate) command_only: bool,
    pub(crate) command_args: Option<Vec<String>>,
    pub(crate) omit_rumi_mcp: bool,
    pub cwd: PathBuf,
    pub prompt: String,
    pub images: Vec<Image>,
    /// Turn log stand-in for `prompt`. Set when the prompt carries a role file
    /// so the archive keeps the path and not the file body.
    pub prompt_log: Option<String>,
    pub kind: &'static str,
    pub allow_tools: bool,
    pub mcp_config: Option<String>,
    pub(crate) session_mcp_data: Option<PathBuf>,
    pub rec: Option<std::sync::Arc<crate::agent::archive::Rec>>,
    pub source_device: String,
    pub source_role: String,
    pub source_job_id: Option<String>,
    /// 卡收尾唤醒来源会话的回执轮：正文是系统回执、不是用户新消息，不走首轮路由。
    pub card_wake: bool,
    /// Checkpoint key (`room` or a sanitized DM pair). Empty skips history load.
    pub history_key: String,
    /// DM peer when history is a direct message; empty for the room.
    pub history_peer: String,
    pub asker: String,
    pub runner: String,
    pub gateway_diag: Option<Arc<Mutex<Option<rumi_core::protocol::GatewayDiag>>>>,
    pub task_id: Option<String>,
    pub(crate) executor_task_lookup: Option<task_read::TaskLookup>,
    /// 点名对话：把执行器写动作的草稿准备交回 Hub；仅主人身份挂载。
    pub(crate) executor_action_prepare: Option<crate::agent::tools::executor::ActionPrepare>,
    /// Hub 按执行器选择的职责正文。
    pub duty: String,
    /// 执行器规则范围；空时用运行配置或当前执行器名。
    pub rules_scope: String,
    /// 执行器清单声明的会话参数，原样并入会话创建/续接请求。
    pub(crate) session_options: Option<Value>,
}

#[cfg(test)]
impl Opts {
    /// 只给单测：字段全默认，按需改。
    pub(crate) fn for_test() -> Self {
        Self {
            bin: PathBuf::from("rumi"),
            command_only: false,
            command_args: None,
            omit_rumi_mcp: false,
            cwd: PathBuf::from("."),
            prompt: String::new(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            session_mcp_data: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            card_wake: false,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            gateway_diag: None,
            task_id: None,
            executor_task_lookup: None,
            executor_action_prepare: None,
            duty: String::new(),
            rules_scope: String::new(),
            session_options: None,
        }
    }
}

/// One warm `llm --headless --stdio`. Chat and full stay on separate processes.
/// `--no-remote` was removed; passing it exits the process and closes stdout.
pub fn server_args(full: bool) -> Vec<String> {
    let mut args: Vec<_> = crate::executor::HEADLESS_TRANSPORT_ARGS
        .into_iter()
        .chain(["--no-auto-update", "--model", "auto", "--log-level", "none"])
        .map(str::to_owned)
        .collect();
    if !full {
        args.extend([
            "--no-custom-instructions".into(),
            "--disable-builtin-mcps".into(),
        ]);
    }
    args
}

pub fn prompt_for(scope: Scope, asker: &str, text: &str, transcript: &[Line]) -> String {
    crate::prompts::task::llm_prompt_for(scope, asker, text, transcript)
}

fn feed(acc: &mut Acc, event: &Value, out: &mut Vec<Ev>) {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data");
    match kind {
        "rumi.task_created" => {
            let id = str_field(data, "taskId");
            if crate::ledger::task::safe(&id) {
                out.push(Ev::ToolEvent {
                    action: "管理任务".into(),
                    target: format!("create {id}"),
                    result: "完成".into(),
                });
            }
        }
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
                    (Some(false), _) => "失败",
                    (_, Some(code)) if code != 0 => "失败",
                    (_, Some(0)) => "完成",
                    (Some(true), _) => "完成",
                    (None, _) => "结束（结果未报告）",
                };
                out.push(Ev::Activity(format!("{}{state}", run.label)));
                let fallback = tool_step(data);
                let (action, target) = run.receipt.as_ref().cloned().or_else(|| run.raw.clone()).unwrap_or_else(|| {
                    (
                        run.label.to_string(),
                        run.path
                            .clone()
                            .or_else(|| {
                                let target = tool_target(&run, fallback);
                                (!target.is_empty()).then(|| target.to_string())
                            })
                            .unwrap_or_default(),
                    )
                });
                let elapsed = run.started.map(|started| started.elapsed());
                let result = if state == "结束（结果未报告）" {
                    "未确认"
                } else {
                    state
                };
                out.push(Ev::ToolEvent {
                    action,
                    target,
                    result: elapsed.map_or_else(
                        || result.to_string(),
                        |elapsed| format!("{result}（{}ms）", elapsed.as_millis()),
                    ),
                });
                if acc.tools.is_empty() {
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
        "permission.requested" | "permission.denied" => on_permission(acc, out, event),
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
            if let Some(code) = event.get("exitCode").and_then(Value::as_i64) {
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
        let text = text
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

pub(crate) enum RoomMentionRoute {
    Write {
        action: String,
        arguments: serde_json::Map<String, Value>,
    },
    PreparedAction {
        action: String,
        command: Vec<String>,
        preview: serde_json::Map<String, Value>,
        draft: serde_json::Map<String, Value>,
    },
    ActionResult {
        action: String,
        body: String,
    },
    Reply {
        text: String,
    },
    ReadResult {
        receipt: super::rig_rmcp::MentionReadReceipt,
        markdown: Option<String>,
    },
    Task {
        context: Option<String>,
        goal: Option<String>,
    },
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RoomMentionDecision {
    Write {
        action: String,
        arguments: serde_json::Map<String, Value>,
    },
    Reply {
        text: String,
    },
    Read {
        tool: String,
        arguments: serde_json::Map<String, Value>,
        table: Option<crate::presentation::TableIntent>,
    },
    Task {
        context: Option<String>,
        goal: Option<String>,
    },
}

pub(crate) async fn resolve_room_mention(
    session: SessionCompletion,
    prompt: String,
    images: &[Image],
    tools: &super::rig_rmcp::MentionTools,
    table_max_bytes: usize,
) -> Result<RoomMentionRoute, String> {
    let system = crate::prompts::system::room_mention_prompt();
    let retry_system = format!(
        "{system}\n上次输出不符合协议。请重新判断原请求，只输出一个符合上述结构的 JSON 对象。"
    );
    let decision = request_room_mention_decision(|retry| {
        let system = if retry { &retry_system } else { &system };
        session.complete(system, prompt.clone(), images)
    })
    .await?;
    match decision {
        RoomMentionDecision::Write { action, arguments } => {
            Ok(RoomMentionRoute::Write { action, arguments })
        }
        RoomMentionDecision::Reply { text } => {
            let text = text.trim();
            if text.is_empty() {
                return Err("会话模型返回了空的答复".into());
            }
            Ok(RoomMentionRoute::Reply {
                text: text.to_owned(),
            })
        }
        RoomMentionDecision::Read {
            tool,
            arguments,
            table,
        } => {
            let (receipt, unchanged_structure) = tools.call(&tool, arguments).await?;
            let markdown = table.and_then(|table| {
                table.markdown(&receipt.body, unchanged_structure.as_ref(), table_max_bytes)
            });
            Ok(RoomMentionRoute::ReadResult { receipt, markdown })
        }
        RoomMentionDecision::Task { context, goal } => Ok(RoomMentionRoute::Task { context, goal }),
    }
}

async fn request_room_mention_decision<F>(
    mut request: impl FnMut(bool) -> F,
) -> Result<RoomMentionDecision, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let raw = request(false).await?;
    if let Ok(decision) = crate::parse_model_report(&raw) {
        return Ok(decision);
    }
    let raw = request(true).await?;
    crate::parse_model_report(&raw)
        .map_err(|error| format!("会话模型两次未返回可解析的决定（{error}）；未执行"))
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum DirectSessionContent<'a> {
    Text(&'a str),
    Parts(Vec<DirectSessionPart<'a>>),
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum DirectSessionPart<'a> {
    Text {
        text: &'a str,
        #[serde(rename = "type")]
        kind: &'static str,
    },
    Image {
        image_url: DirectSessionImage<'a>,
        #[serde(rename = "type")]
        kind: &'static str,
    },
}

#[derive(serde::Serialize)]
struct DirectSessionImage<'a> {
    #[serde(serialize_with = "serialize_image_data_url")]
    url: &'a Image,
}

fn serialize_image_data_url<S: serde::Serializer>(
    image: &&Image,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!(
        "data:{};base64,{}",
        image.mime_type, image.data
    ))
}

fn direct_session_messages<'a>(
    system: &'a str,
    prompt: &'a str,
    images: &'a [Image],
) -> [model_gateway::CompletionMessage<DirectSessionContent<'a>>; 2] {
    use model_gateway::CompletionMessage;

    let content = if images.is_empty() {
        DirectSessionContent::Text(prompt)
    } else {
        let mut parts = Vec::with_capacity(images.len() + 1);
        parts.push(DirectSessionPart::Text {
            text: prompt,
            kind: "text",
        });
        parts.extend(images.iter().map(|image| DirectSessionPart::Image {
            image_url: DirectSessionImage { url: image },
            kind: "image_url",
        }));
        DirectSessionContent::Parts(parts)
    };
    [
        CompletionMessage {
            content: DirectSessionContent::Text(system),
            role: "system",
        },
        CompletionMessage {
            content,
            role: "user",
        },
    ]
}

pub(crate) struct SessionCompletion {
    config: model_gateway::ChatConfig,
    timeout: Duration,
    transport: SessionTransport,
}

enum SessionTransport {
    Rig(super::rig_loop::OneShotGateway),
    Direct {
        endpoint: model_gateway::DirectEndpoint,
        key: String,
    },
}

impl SessionCompletion {
    pub(crate) fn load(data: &Path) -> Result<Self, String> {
        Self::configured(data)?.ok_or_else(|| "Hub 未配置会话模型网关".into())
    }

    pub(crate) fn configured(data: &Path) -> Result<Option<Self>, String> {
        let Some(mut config) = model_gateway::config_from(data)? else {
            return Ok(None);
        };
        if let Some(model) = config.model_routing.session.take() {
            config.model = model;
        }
        let (timeout, transport) = if config.enable_rig_loop {
            let timeout = model_gateway::gateway_timeout(&config).map_err(gateway_error)?;
            let gateway = super::rig_loop::OneShotGateway::load(data, &config)?;
            (timeout, SessionTransport::Rig(gateway))
        } else {
            let endpoint = model_gateway::DirectEndpoint::load(&config).map_err(gateway_error)?;
            let key = crate::config::llm_key(Some(data), &config.key_file)
                .map_err(|_| "Hub 未配置可读的模型密钥")?;
            (
                endpoint.timeout(),
                SessionTransport::Direct { endpoint, key },
            )
        };
        Ok(Some(Self {
            config,
            timeout,
            transport,
        }))
    }

    pub(crate) async fn complete(
        &self,
        system: &str,
        prompt: String,
        images: &[Image],
    ) -> Result<String, String> {
        tokio::time::timeout(self.timeout, async {
            match &self.transport {
                SessionTransport::Rig(rig) => {
                    use rig_core::message::{ImageMediaType, Message, UserContent};
                    let mut content = Vec::with_capacity(images.len() + 1);
                    content.push(UserContent::text(prompt));
                    content.extend(images.iter().map(|image| {
                        UserContent::image_base64(&image.data, Some(ImageMediaType::PNG), None)
                    }));
                    rig.complete(&self.config, system, Message::User { content })
                        .await
                }
                SessionTransport::Direct { endpoint, key } => endpoint
                    .clone()
                    .complete(
                        &self.config,
                        key,
                        direct_session_messages(system, &prompt, images),
                    )
                    .await
                    .map_err(gateway_error),
            }
        })
        .await
        .map_err(|_| "会话模型请求超时")?
    }
}

fn tool_run(data: Option<&Value>) -> ToolRun {
    let raw_name = tool_name(data);
    let name = raw_name.to_ascii_lowercase();
    let name = name.rsplit(['/', '.']).next().unwrap_or(&name);
    let command = arg_str(data, "command").unwrap_or_default();
    let display = data.and_then(|d| d.get("display"));
    let custom_label = display_label(display.and_then(|d| d.get("label")));
    let custom = custom_label.is_some();
    let label = match custom_label {
        Some(label) => label,
        None => match name {
            "sql" => "数据操作",
            "task" | "agent" => "子代理派发",
            "read_agent" | "list_agents" => "子代理状态核对",
            "write_agent" => "子代理协调",
            _ if name.contains("network") => "网络取证",
            _ if name.contains("computer-use") => "界面检查",
            _ if name.contains("browser") || name.contains("playwright") => "浏览器检查",
            "bash" | "shell" | "powershell" if is_check_command(&command) => "测试",
            _ => match tool_step(data) {
                "正在读文件中" => "读取文件",
                "正在搜索中" => "检索",
                "正在改文件中" => "修改",
                "正在跑命令中" => "执行",
                "正在查资料中" => "查询资料",
                _ => "调用",
            },
        }
        .to_string(),
    };
    let path = display
        .and_then(|d| d.get("path"))
        .and_then(Value::as_str)
        .filter(|s| safe_report_path(s))
        .map(str::to_string)
        .or_else(|| {
            if tool_step(data) == "正在改文件中" {
                ["path", "file", "filePath"]
                    .iter()
                    .find_map(|key| arg_str(data, key))
                    .filter(|s| safe_report_path(s))
            } else {
                None
            }
        });
    let keyword = display_keyword(display.and_then(|d| d.get("keyword")))
        .or_else(|| tool_keyword(data, name, &command));
    ToolRun {
        label,
        custom,
        receipt: (crate::agent::tools::task::is_task_tool(name)
            || matches!(name, "rumi_note" | "rumi_cron"))
        .then(|| {
            let args = serde_json::json!({
                "action": arg_str(data, "action"),
                "task_id": arg_str(data, "task_id"),
                "id": arg_str(data, "id"),
                "name": arg_str(data, "name"),
            });
            (
                crate::agent::rig_hook::tool_action_name(name),
                crate::agent::rig_hook::tool_event_target(name, &args),
            )
        }),
        name: safe_tool_name(&raw_name),
        raw: raw_tool_step(data, &raw_name, name, &command, custom),
        keyword,
        path,
        started: None,
    }
}

/// Copilot 等执行器的工具步骤按原样记录：原始工具名 + 原始关键参数。
/// 只做单行化、`secretish` 脱敏和长度裁剪（动作 ≤48 字、参数 ≤96 字，与账本字段约束一致）。
/// 适配器自带 `display.label` 的仍用其结构化展示；任务/笔记/定时工具仍走原回执名。
fn raw_tool_step(
    data: Option<&Value>,
    raw_name: &str,
    name: &str,
    command: &str,
    custom: bool,
) -> Option<(String, String)> {
    if custom
        || crate::agent::tools::task::is_task_tool(name)
        || matches!(name, "rumi_note" | "rumi_cron")
    {
        return None;
    }
    let tool = one_line(raw_name.trim());
    if tool.is_empty()
        || tool.chars().count() > 48
        || secretish(&tool)
        || !crate::ledger::task::tool_event_action_valid(&tool)
    {
        return None;
    }
    Some((tool, raw_tool_target(data, name, command)))
}

fn raw_tool_target(data: Option<&Value>, name: &str, command: &str) -> String {
    let clean = |text: &str| -> Option<String> {
        let text = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() || secretish(&text) {
            return None;
        }
        Some(if text.chars().count() > 96 {
            let mut clipped: String = text.chars().take(95).collect();
            clipped.push('…');
            clipped
        } else {
            text
        })
    };
    let pick = |keys: &[&str]| keys.iter().find_map(|key| arg_str(data, key));
    let target = if matches!(name, "bash" | "shell" | "powershell" | "run" | "exec") {
        (!command.is_empty()).then(|| command.to_string())
    } else if matches!(name, "apply_patch" | "patch") {
        patch_paths(data).or_else(|| pick(&["path", "file", "filePath"]))
    } else {
        pick(&["path", "file", "filePath", "file_path"])
            .or_else(|| pick(&["pattern", "glob", "query", "url"]))
            .or_else(|| (!command.is_empty()).then(|| command.to_string()))
    };
    target.as_deref().and_then(clean).unwrap_or_default()
}

/// `apply_patch` 文本里涉及的全部文件路径，按出现顺序去重。
fn patch_paths(data: Option<&Value>) -> Option<String> {
    let args = data
        .and_then(|d| d.get("arguments"))
        .or_else(|| data.and_then(|d| d.get("input")));
    let text = args.and_then(Value::as_str)?;
    let mut paths: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim) {
        let target = line
            .strip_prefix("*** Move to: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Add File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "));
        if let Some(target) = target.map(str::trim).filter(|t| !t.is_empty()) {
            if !paths.contains(&target) {
                paths.push(target);
            }
        }
    }
    (!paths.is_empty()).then(|| paths.join(" "))
}

/// 适配器展示标签须直接可作工具回执动作名：字符口径与账本校验一致，超长硬截断。
fn display_label(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?;
    let first = raw.lines().next().unwrap_or("").trim();
    let label: String = first.chars().take(24).collect();
    let label = label.trim_end().to_string();
    (!label.is_empty()
        && !secretish(&label)
        && crate::ledger::task::tool_event_action_valid(&label))
    .then_some(label)
}

fn display_keyword(value: Option<&Value>) -> Option<String> {
    let text = one_line(value?.as_str()?);
    (!text.is_empty() && !secretish(&text)).then(|| clip_width(&text, 32))
}

fn tool_status(run: &ToolRun, elapsed: Option<Duration>, fallback: &'static str) -> String {
    let action = if run.custom {
        run.label.as_str()
    } else {
        short_action(&run.label, fallback)
    };
    let mut target = tool_target(run, fallback);
    if matches!(action, "检索" | "执行" | "调用") && (target.is_empty() || target == action) {
        target = fallback_target(&run.label, fallback);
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
    match run.keyword.as_deref() {
        Some(keyword) => keyword,
        None if run.custom => "",
        None => fallback_target(&run.label, fallback),
    }
}

fn short_action(label: &str, fallback: &str) -> &'static str {
    match label {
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

fn is_check_command(command: &str) -> bool {
    let command = effective_shell_command(command);
    let starts = |prefix: &str| {
        command == prefix
            || command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with("&&"))
    };
    [
        "cargo check",
        "cargo test",
        "node --check",
        "npm test",
        "npm run test",
        "npm run typecheck",
        "npm run lint",
        "npm run check",
    ]
    .iter()
    .any(|c| starts(c))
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
        &crate::security::perm::load(crate::data_dir(), crate::security::perm::Lane::Task),
        event,
    );
}

fn on_permission_with(
    acc: &mut Acc,
    out: &mut Vec<Ev>,
    policy: &crate::security::perm::Policy,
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
    let message = carried.or_else(|| crate::security::perm::reply(policy, event).denial);
    if let Some(message) = message {
        acc.denied = Some(message.clone());
        push_status(acc, out, &message);
        out.push(Ev::Trace(format!(
            "{message}（{}）",
            crate::security::perm::describe(policy)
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

pub(crate) fn secretish(s: &str) -> bool {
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

fn finish(acc: &mut Acc) -> Result<String, String> {
    if !acc.answer.is_empty() {
        return Ok(std::mem::take(&mut acc.answer));
    }
    if !acc.streamed.is_empty() {
        return Ok(std::mem::take(&mut acc.streamed));
    }
    Err(acc.err.take().unwrap_or_else(|| "没有回复".into()))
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

fn headless_tools_enabled(opts: &Opts) -> bool {
    opts.allow_tools && !crate::agent::tools::is_session_lane(opts.kind)
}

fn headless_permissions_preflight(opts: &Opts, data: Option<&Path>) -> Result<(), String> {
    use crate::security::perm::{self, Lane, Policy};

    if !headless_tools_enabled(opts) {
        return Ok(());
    }
    if let Policy::Broken { message } = perm::load(data, Lane::Task) {
        return Err(format!(
            "执行器工具权限配置无效：{message}；请在执行设备修正后续跑"
        ));
    }
    Ok(())
}

fn headless_mcp_config(opts: &Opts) -> Option<&str> {
    if opts.omit_rumi_mcp {
        return opts
            .command_args
            .is_none()
            .then_some(r#"{"mcpServers":{}}"#);
    }
    opts.mcp_config
        .as_deref()
        .filter(|_| headless_tools_enabled(opts))
}

#[derive(Default)]
struct HeadlessLaunch<'a> {
    full: bool,
    args: Option<&'a [String]>,
    mcp_config: Option<&'a str>,
    skip_mcp: bool,
    /// 会话实际工作目录。进程可能锚定主 checkout，编译目录按它解析。
    cargo_cwd: Option<&'a Path>,
}

impl<'a> From<&'a Opts> for HeadlessLaunch<'a> {
    fn from(opts: &'a Opts) -> Self {
        Self {
            full: headless_tools_enabled(opts),
            args: opts.command_args.as_deref(),
            mcp_config: headless_mcp_config(opts),
            skip_mcp: opts.command_args.is_some() && opts.omit_rumi_mcp,
            cargo_cwd: Some(opts.cwd.as_path()),
        }
    }
}

impl HeadlessLaunch<'_> {
    fn spawn_args(&self, mcp_path: Option<&Path>) -> Vec<String> {
        let mut args = self
            .args
            .map_or_else(|| server_args(self.full), <[String]>::to_vec);
        if let Some(path) = mcp_path {
            args.extend([
                "--additional-mcp-config".into(),
                format!("@{}", path.display()),
            ]);
        }
        args
    }
}

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    drive_turn(Entry::Default, opts, tx, cancel).await
}

pub(crate) async fn resume(
    voice: &str,
    session: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if session.trim().is_empty() {
        return Err("LLM 原会话 ID 为空；未新建会话".into());
    }
    drive_turn(Entry::Resume { voice, session }, opts, tx, cancel).await
}

/// Independent conversation engine. Never shares the task engine's ask lock or tools.
pub async fn run_side(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    drive_turn(Entry::Side, opts, tx, cancel).await
}

/// One llm process per mounted agent per repo. Does not share the chat engine.
pub async fn run_voice(
    voice: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    drive_turn(Entry::Voice(voice), opts, tx, cancel).await
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Default,
    Side,
    Voice(&'a str),
    Resume { voice: &'a str, session: &'a str },
}

impl Entry<'_> {
    fn engine_route(self, opts: &Opts) -> (String, Option<PathBuf>) {
        let (mut key, cwd) = match self {
            Self::Side => (format!("side\0{}", opts.bin.display()), None),
            Self::Default | Self::Resume { voice: "", .. } => (
                bin_key(
                    &opts.bin,
                    headless_tools_enabled(opts),
                    headless_mcp_config(opts),
                ),
                None,
            ),
            Self::Voice(voice) | Self::Resume { voice, .. } => {
                // 同仓全部 worktree 共用一个热进程；会话目录仍由 session.create
                // 的 workingDirectory 逐会话下发。
                let (spawn, identity) = crate::repo_policy::voice_engine_anchor(&opts.cwd);
                (headless_voice_key(voice, opts, &identity), Some(spawn))
            }
        };
        if let Some(args) = &opts.command_args {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            args.hash(&mut hasher);
            opts.omit_rumi_mcp.hash(&mut hasher);
            headless_mcp_config(opts).hash(&mut hasher);
            key.push_str(&format!("\0argv:{:016x}", hasher.finish()));
        }
        (key, cwd)
    }
}

async fn drive_turn(
    entry: Entry<'_>,
    mut opts: Opts,
    tx: mpsc::Sender<Ev>,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    let session = match entry {
        Entry::Resume { session, .. } => Some(session),
        _ => None,
    };
    // Resume keeps its original session-request cancellation and raw engine errors.
    if session.is_none() && *cancel.borrow() {
        return Err(STOPPED.into());
    }
    if matches!(entry, Entry::Side) {
        opts.allow_tools = false;
    }
    if session.is_none() {
        let _ = tx.send(Ev::Status("正在接通中".into())).await;
    }
    if let Some(config) = gateway_config_for(opts.command_only)? {
        return run_gateway_turn(&opts, &tx, &mut cancel, config, session).await;
    }
    let started = Instant::now();
    let (key, cwd) = entry.engine_route(&opts);
    let engine = engine_for_key(&key, &opts.bin, cwd.as_deref(), HeadlessLaunch::from(&opts))
        .await
        .map_err(|error| {
            if session.is_some() {
                error
            } else {
                startup_error(&opts, started, error)
            }
        })?;
    engine
        .turn_session(
            &opts,
            &tx,
            &mut cancel,
            TurnBudget::default(),
            started,
            session,
        )
        .await
}

fn headless_voice_key(voice: &str, opts: &Opts, identity: &Path) -> String {
    let key = voice_key(voice, &opts.bin, identity, headless_mcp_config(opts));
    if headless_tools_enabled(opts) {
        key
    } else {
        format!("chat\0{key}")
    }
}

pub(crate) fn gateway_error(error: ModelError) -> String {
    match error {
        ModelError::GatewayTimedOut { .. } => "LLM 网关超时".into(),
        ModelError::HttpStatus(code) => format!("LLM 网关返回 HTTP {code}"),
        ModelError::InvalidConfiguration(reason) => format!("LLM 配置无效：{reason}"),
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
    model_gateway::config_from(data)
}

fn gateway_http_section(
    requested_at: &str,
    http: &HttpRecord,
    failure: Option<&model_gateway::HttpFailureBody>,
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
        "version": crate::build_title(),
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
    mut config: ChatConfig,
    session: Option<&str>,
) -> Result<String, String> {
    if session.is_some() {
        return Err("模型网关不支持续接 headless 会话；未新建会话".into());
    }
    let started = Instant::now();
    let cancelled = *cancel.borrow();
    if let Some(rec) = &opts.rec {
        let shown = opts.prompt_log.as_deref().unwrap_or(opts.prompt.as_str());
        rec_section_safe(rec, &format!("prompt {}", opts.kind), shown);
    }
    if cancelled {
        let result = Err(STOPPED.into());
        record_gateway_outcome(opts, &result, started, None, None);
        return result;
    }
    let (lane, model) = if crate::agent::tools::is_session_lane(opts.kind) {
        ("session", config.model_routing.session.take())
    } else {
        ("background", config.model_routing.background.take())
    };
    if let Some(model) = model {
        config.model = model;
    }
    if let Some(rec) = &opts.rec {
        rec.section(
            "model_route",
            &json!({"lane": lane, "model": config.model}).to_string(),
        );
    }
    let log_cap = crate::agent::archive::TurnLogCap {
        active_max_bytes: config.turn_log_active_max_bytes,
        archive_max_bytes: config.turn_log_archive_max_bytes,
    };
    if config.enable_rig_loop {
        let _ = tx.send(Ev::Status("正在循环执行中".into())).await;
        let result = crate::agent::rig_loop::run(opts, tx, cancel, &config).await;
        record_gateway_outcome(opts, &result, started, Some("rig"), Some(log_cap));
        return result;
    }
    let request_time = rumi_core::protocol::stamp();
    let system = crate::prompts::system::system_prompt(&config, opts);
    let messages = json!([
        {"role":"system","content":system},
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
            let reason = gateway_log(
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
                &gateway_log(&gateway_http_section(
                    &request_time,
                    http,
                    failure,
                    &opts.source_device,
                    &opts.source_role,
                    opts.source_job_id.as_deref(),
                )),
            );
        }
    }
    record_gateway_outcome(opts, &result, started, None, Some(log_cap));
    let answer = result?;
    let _ = tx.send(Ev::Replace(answer.clone())).await;
    Ok(answer)
}

fn record_gateway_outcome(
    opts: &Opts,
    result: &Result<String, String>,
    started: Instant,
    loop_runtime: Option<&str>,
    log_cap: Option<crate::agent::archive::TurnLogCap>,
) {
    let Some(rec) = &opts.rec else {
        return;
    };
    match result {
        Ok(answer) => rec_section_safe(rec, "result", answer),
        Err(error) => rec_section_safe(rec, "error", error),
    }
    let elapsed = started.elapsed().as_millis();
    let mut timing = json!({
        "kind": opts.kind,
        "prompt_bytes": opts.prompt.len(),
        "response_ms": elapsed,
        "total_ms": elapsed,
        "success": result.is_ok(),
    });
    if let Some(runtime) = loop_runtime {
        timing["loop_runtime"] = json!(runtime);
    }
    rec.section("timing", &timing.to_string());
    if let Some(cap) = log_cap {
        let _ = crate::agent::archive::enforce_turn_log_cap(
            &turn_log_data_dir(rec),
            Some(rec.turn_path()),
            cap,
        );
    }
}

fn voice_key(voice: &str, bin: &Path, identity: &Path, mcp_config: Option<&str>) -> String {
    format!(
        "voice\0{voice}\0{}\0{}\0{}",
        bin.display(),
        identity.display(),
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

async fn engine_for(
    bin: &Path,
    full: bool,
    mcp_config: Option<&str>,
) -> Result<Arc<Engine>, String> {
    engine_for_key(
        &bin_key(bin, full, mcp_config),
        bin,
        None,
        HeadlessLaunch {
            full,
            mcp_config,
            ..Default::default()
        },
    )
    .await
}

async fn engine_for_key(
    key: &str,
    bin: &Path,
    cwd: Option<&Path>,
    launch: HeadlessLaunch<'_>,
) -> Result<Arc<Engine>, String> {
    let voice = voice_name(key);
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
    let engine = Engine::spawn(&bin, voice.clone(), cwd, launch).await?;
    let healthy = engine.healthy();
    pool()
        .lock()
        .unwrap()
        .insert(key.to_string(), engine.clone());
    if voice.is_some() && !healthy {
        pool().lock().unwrap().remove(key);
        engine.kill();
        return Err("llm 已退出".into());
    }
    Ok(engine)
}

struct Engine {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    rpc: Arc<Rpc>,
    stderr: Arc<Mutex<String>>,
    voice: Option<String>,
    exited: AtomicBool,
}

struct Rpc {
    stdin: tokio::sync::Mutex<ChildStdin>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>,
    events: Mutex<HashMap<String, SessionEvents>>,
    dead: AtomicBool,
    cause: Mutex<String>,
}

struct SessionEvents {
    tx: mpsc::UnboundedSender<Value>,
    tool_lane: Option<crate::security::perm::Lane>,
    read_access: Option<task_read::Access>,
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
        crate::agent::tools::unregister_session_task(&self.sid);
    }
}

fn fallback_token() -> Option<String> {
    for k in ["RUMI_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if std::env::var_os(k).is_some_and(|v| !v.is_empty()) {
            return None;
        }
    }
    let dir = crate::data_dir()?;
    crate::config::github_token(dir)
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
        "工作目录不存在：{}。请在执行设备上确认路径；若这是其他设备的绝对路径，请改用 ~/... 路径",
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
                "找不到执行命令 `{}`。请检查路径是否存在且可执行。",
                bin.display()
            );
        }
    }
    format!("无法启动执行命令 `{}`：{error}", bin.display())
}

impl Engine {
    async fn spawn(
        bin: &Path,
        voice: Option<String>,
        cwd: Option<&Path>,
        launch: HeadlessLaunch<'_>,
    ) -> Result<Arc<Engine>, String> {
        let mcp_path = match launch.mcp_config {
            Some(config) => Some(write_spawn_mcp_config(config)?),
            None if launch.skip_mcp => None,
            None => crate::client::device::managed_mcp_config_path(),
        };
        let mut cmd = Command::new(bin);
        cmd.args(launch.spawn_args(mcp_path.as_deref()))
            .env(crate::security::perm::TASK_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            validate_spawn_cwd(dir)?;
            cmd.current_dir(dir);
            let requested = launch.cargo_cwd.unwrap_or(dir);
            if let Some(target) = crate::repo_policy::engine_cargo_target(requested)? {
                cmd.env("CARGO_TARGET_DIR", target);
            }
        }
        // SSH 等拿不到钥匙串的会话里，llm 读不到登录态。没设令牌变量时，
        // 用 rumi.key 的 github 键补上；旧位置是数据目录里的 llm.token（权限 600，
        // 只读不写日志），两者都没有就返回 None。
        if launch.args.is_none() {
            cmd.env("TOOL_SEARCH", "true");
            if let Some(tok) = fallback_token() {
                cmd.env("RUMI_GITHUB_TOKEN", tok);
            }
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
        } else if let Some(hint) = crate::onboarding::llm_protocol_hint(&extra) {
            hint
        } else {
            format!("{err}: {extra}")
        }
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
        kill_pid(self.pid);
        if let Ok(mut child) = self.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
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
                            if let Some(rec) = rec {
                                rec.event(&event);
                            }
                            clock.observe(&event);
                            let mut out = Vec::new();
                            feed(acc, &event, &mut out);
                        }
                        Err(budget_error(stage, budget, &acc.changes))
                    }
                }
            }
        }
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
        headless_permissions_preflight(opts, crate::data_dir())
            .map_err(|error| startup_error(opts, started, error))?;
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
        let mut events = self.rpc.listen(&sid, opts);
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
            if let Some(task_id) = opts.task_id.as_deref().filter(|id| !id.trim().is_empty()) {
                crate::agent::tools::register_session_task(&sid, task_id);
            }
            if let Some(origin) = crate::agent::tools::session_task_origin(
                &opts.history_key,
                opts.source_job_id.as_deref(),
            ) {
                crate::agent::tools::register_session_origin(&sid, origin);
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
                send_params(&sid, opts, &cli_rules(opts)),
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
            // 执行途中追问：hub 把追问投进按 job 归属的收件箱（与 rig 循环同一入口）。
            // headless 引擎用 session.send 的 immediate 模式在下一个工具→模型边界插进本轮，
            // 见到 user.message 回显才向 hub 确认；没确认的由 hub 轮末按原样续跑，不丢。
            let followup_job = if opts.kind == "compact" {
                String::new()
            } else {
                opts.source_job_id.clone().unwrap_or_default()
            };
            let mut followup_tick = tokio::time::interval(Duration::from_millis(500));
            followup_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut pending_followups: Vec<(crate::agent::followup::Followup, String)> = Vec::new();
            let outcome = loop {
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
                    _ = followup_tick.tick(), if !followup_job.is_empty() => {
                        for item in crate::agent::followup::drain(&followup_job) {
                            let text = crate::agent::followup::message_text(&item.text);
                            let params = json!({"sessionId": sid, "prompt": text, "mode": "immediate"});
                            let sent = tokio::time::timeout(
                                Duration::from_secs(10),
                                self.rpc.call("session.send", params),
                            ).await;
                            match sent {
                                Ok(Ok(_)) => pending_followups.push((item, text)),
                                _ => {
                                    let _ = tx.send(Ev::Trace("追问投递失败，留待轮末续跑".into())).await;
                                    crate::agent::followup::push(&followup_job, &item.id, &item.text);
                                }
                            }
                        }
                    }
                    ev = events.recv() => {
                        let Some(ev) = ev else {
                            break Err(self.annotate(self.rpc.cause()));
                        };
                        let kind = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if let Some(rec) = &opts.rec {
                            rec.event(&ev);
                        }
                        clock.observe(&ev);
                        if matches!(kind, "tool.execution_start" | "tool.execution_complete" | "external_tool.requested") {
                            let _ = tx.send(Ev::Execution(clock.execution())).await;
                            let _ = tx.send(Ev::Status(clock.status())).await;
                        }
                        let mut out = Vec::new();
                        feed(&mut acc, &ev, &mut out);
                        for item in out {
                            let _ = tx.send(item).await;
                        }
                        if let Some(msg) = acc.denied.take() {
                            abort = true;
                            break Err(msg);
                        }
                        if kind == "user.message" {
                            if let Some(content) = ev.get("data").and_then(|d| d.get("content")).and_then(|c| c.as_str()) {
                                if let Some(pos) = pending_followups.iter().position(|(_, text)| text == content) {
                                    let (item, _) = pending_followups.remove(pos);
                                    let _ = tx.send(Ev::ToolEvent {
                                        action: crate::agent::followup::INJECTED_ACTION.into(),
                                        target: item.id,
                                        result: String::new(),
                                    }).await;
                                    let _ = tx.send(Ev::Milestone(format!(
                                        "已插入追问：{}",
                                        crate::clip_head(item.text.trim(), 60)
                                    ))).await;
                                }
                            }
                        }
                        if matches!(kind, "session.error" | "session.idle" | "assistant.idle") {
                            break finish(&mut acc);
                        }
                    }
                }
            };
            if !followup_job.is_empty() {
                let _ = crate::agent::followup::drain(&followup_job);
            }
            outcome
        }
        .await;
        abort |= result.is_err();
        abort |= result.as_ref().is_err_and(|error| error == STOPPED);
        self.rpc.events.lock().unwrap().remove(&sid);
        while let Ok(event) = events.try_recv() {
            if let Some(rec) = &opts.rec {
                rec.event(&event);
            }
            clock.observe(&event);
            feed(&mut acc, &event, &mut Vec::new());
        }
        // 最终回复超大时整段落盘，回给 hub/聊天/task_result 的只有头尾 + 路径。
        let result = match (&opts.rec, result) {
            (Some(rec), Ok(s)) => Ok(rec.spill_text(s)),
            (_, r) => r,
        };
        let mut timing = clock.report();
        timing["kind"] = json!(opts.kind);
        timing["prompt_bytes"] = json!(opts.prompt.len());
        timing["response_ms"] = timing["total_ms"].clone();
        let mut result = result
            .and_then(|s| {
                if opts.kind == "chat" {
                    let s = crate::presentation::trim_owned(s);
                    if s.is_empty() {
                        return Err("闲聊没有返回正文；未执行任何任务".into());
                    }
                    Ok(s)
                } else {
                    Ok(s)
                }
            })
            .map_err(|s| {
                if s == STOPPED || opts.kind == "compact" {
                    s
                } else {
                    technical_error(&s)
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
        let stats = rumi_core::protocol::TurnStats {
            tool_calls: u32::try_from(clock.tool_calls).unwrap_or(u32::MAX),
            elapsed_ms: timing["total_ms"].as_u64().unwrap_or_default(),
        };
        let timing = timing.to_string();
        if let Some(rec) = &opts.rec {
            rec.section("timing", &timing);
        }
        let _ = tx.send(Ev::Trace(format!("turn_timing {timing}"))).await;
        let _ = tx.send(Ev::TurnStats(stats)).await;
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
    rec.section(name, &gateway_log(body));
}

fn cli_rules(opts: &Opts) -> String {
    execution_rules(
        &opts.rules_scope,
        &crate::prompts::system::executor_scope(&opts.runner),
    )
}

pub(crate) fn execution_rules(rules_scope: &str, executor: &str) -> String {
    let config = match load_gateway_config_if_present() {
        Ok(Some(config)) => config,
        Ok(None) => rule_runtime_config(),
        Err(error) => {
            crate::log_err_here(&format!("读取规则笔记配置失败：{error}"));
            rule_runtime_config()
        }
    };
    crate::prompts::system::rule_notes_block(
        &super::tools::note::notes_dir(),
        &config,
        rules_scope,
        executor,
    )
}

fn rule_runtime_config() -> ChatConfig {
    let mut config = ChatConfig::default();
    if let Some(runtime) = crate::data_dir().and_then(crate::config::runtime) {
        runtime.apply(&mut config);
    }
    config
}

fn send_params(sid: &str, opts: &Opts, rules: &str) -> Value {
    use crate::prompts::system::{attach_rules, chat_tail, for_chat_reply};
    let prompt = if for_chat_reply(opts.kind) {
        std::borrow::Cow::Owned(chat_tail(&opts.prompt))
    } else {
        std::borrow::Cow::Borrowed(opts.prompt.as_str())
    };
    let prompt = attach_rules(rules, &prompt);
    let prompt = crate::prompts::duty::attach_duty(&opts.duty, &prompt);
    let mut params = json!({"sessionId": sid, "prompt": prompt});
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

fn turn_params(sid: &str, opts: &Opts) -> Value {
    let policy = crate::security::perm::load(
        crate::data_dir(),
        crate::security::perm::Lane::for_turn(opts.kind),
    );
    let mut params = turn_tool_params(sid, opts, &policy);
    if opts.kind == "chat" {
        params["reasoningEffort"] = json!("low");
    }
    params
}

fn turn_tool_params(
    sid: &str,
    opts: &Opts,
    policy: &dyn crate::security::perm::PermissionPolicy,
) -> Value {
    let mut tools = if opts.allow_tools {
        crate::agent::tools::advertised_for(policy)
    } else {
        Vec::new()
    };
    if task_read::Access::for_turn(opts).is_some() {
        if policy.allow(task_read::NAME) {
            tools.retain(|tool| tool["name"] != task_read::NAME);
            tools.push(task_read::definition());
        }
        if policy.allow(crate::agent::tools::executor::NAME) {
            tools.push(crate::agent::tools::executor::definition());
        }
    }
    with_local_tools(sid, &opts.cwd, headless_tools_enabled(opts), tools)
}

fn worker_params(
    sid: &str,
    opts: &Opts,
    dir: Option<&Path>,
    voice: Option<&str>,
) -> Result<Value, String> {
    let mut params = pinned_worker_params(sid, opts, dir, voice)?;
    // 执行器清单声明的会话参数最后并入，覆盖同名默认（含钉死的模型）。
    if let Some(Value::Object(fields)) = &opts.session_options {
        for (key, value) in fields {
            params[key.as_str()] = value.clone();
        }
    }
    Ok(params)
}

fn pinned_worker_params(
    sid: &str,
    opts: &Opts,
    dir: Option<&Path>,
    voice: Option<&str>,
) -> Result<Value, String> {
    let mut params = turn_params(sid, opts);
    // plain=具名 worker；workspace=rumi 工作区任务（hub 空 voice）。其余保留 CLI 默认。
    if !matches!(opts.kind, "plain" | "workspace") || !opts.allow_tools {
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
    // rumi 工作区任务 hub 传空 voice；回退 rumi / default，否则钉死模型不生效。
    let key = voice
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("rumi");
    let model = models
        .get(key)
        .or_else(|| models.get("default"))
        .or_else(|| (key != "rumi").then(|| models.get("rumi")).flatten());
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

fn with_local_tools(sid: &str, cwd: &Path, native_tools: bool, tools: Vec<Value>) -> Value {
    let mut params = json!({
        "sessionId": sid,
        "clientName": "rumi",
        "streaming": true,
        // 每次工具调用都来问。放行名单是 rumi.config.json 的 permissions 节。
        "requestPermission": true,
        "requestUserInput": false,
        "requestElicitation": false,
        "hooks": true,
        "workingDirectory": cwd.display().to_string(),
        "envValueMode": "direct",
        "infiniteSessions": {"enabled": false},
    });
    // 只广告当前策略放行的本地工具。批准开关仍是 requestPermission。
    if !native_tools {
        params["availableTools"] = json!(tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .map(|name| format!("custom:{name}"))
            .collect::<Vec<_>>());
    }
    if !tools.is_empty() {
        params["tools"] = Value::Array(tools);
    }
    params
}

impl Rpc {
    fn listen(&self, sid: &str, opts: &Opts) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.events.lock().unwrap().insert(
            sid.to_string(),
            SessionEvents {
                tx,
                tool_lane: opts
                    .allow_tools
                    .then(|| crate::security::perm::Lane::for_turn(opts.kind)),
                read_access: task_read::Access::for_turn(opts),
            },
        );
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
                let result = self.permission_decision(params, params["sessionId"].as_str(), true);
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            }
            "tool.call" => {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "Headless tool protocol v2 is no longer supported; use v3"},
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
        let _ = self.write(&msg).await;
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
        let Some((tool_lane, read_access)) = self
            .events
            .lock()
            .unwrap()
            .get(&sid)
            .map(|events| (events.tool_lane, events.read_access.clone()))
        else {
            return;
        };
        if ev.get("type").and_then(|t| t.as_str()) == Some("permission.requested") {
            if let Some(request_id) = ev.get("data").and_then(|d| d.get("requestId")).cloned() {
                let result = self.permission_decision(
                    &ev,
                    Some(&sid),
                    tool_lane != Some(crate::security::perm::Lane::Task),
                );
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
                let handled = crate::agent::tools::handle_event(
                    &sid,
                    &requested,
                    tool_lane,
                    read_access.as_ref(),
                )
                .await;
                let body = match handled {
                    Ok(Some(body)) => body,
                    Ok(None) => return,
                    Err(error) => {
                        rpc.bridge_error(&sid, &error);
                        return;
                    }
                };
                let result = &body["result"];
                if requested["data"]["toolName"]
                    .as_str()
                    .is_some_and(crate::agent::tools::task::is_task_tool)
                    && requested["data"]["arguments"]["action"]
                        .as_str()
                        .is_some_and(|action| {
                            action.eq_ignore_ascii_case("create")
                                || action.eq_ignore_ascii_case("promote")
                        })
                    && result["resultType"] == "success"
                {
                    if let Some(id) = result["textResultForLlm"]
                        .as_str()
                        .and_then(crate::agent::tools::task::created_id)
                    {
                        if let Some(events) = rpc.events.lock().unwrap().get(&sid) {
                            let _ = events.tx.send(json!({
                                "type": "rumi.task_created", "data": {"taskId": id},
                            }));
                        }
                    }
                }
                let response = tokio::time::timeout(
                    Duration::from_secs(20),
                    rpc.call("session.tools.handlePendingToolCall", body),
                )
                .await;
                rpc.bridge_result(&sid, "session.tools.handlePendingToolCall", response);
            });
        }
        if let Some(events) = self.events.lock().unwrap().get(&sid) {
            let _ = events.tx.send(ev);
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
        if let Some(events) = self.events.lock().unwrap().get(sid) {
            let _ = events.tx.send(json!({"type":"session.error",
                    "data":{"message":technical_error(&reason)}}));
        }
    }

    /// `surface` 为真时，拒绝会推进当前会话的事件流，让这一轮以中文原因结束。
    /// 事件路径自己会把 `permission.requested` 送进同一条流，这里不再发第二次。
    fn permission_decision(&self, params: &Value, sid: Option<&str>, surface: bool) -> Value {
        use crate::security::perm::{self, Reply};
        let lane = sid.and_then(|sid| {
            self.events
                .lock()
                .unwrap()
                .get(sid)
                .and_then(|events| events.tool_lane)
        });
        let reply = match lane {
            Some(perm::Lane::Task) => {
                perm::reply(&perm::load(crate::data_dir(), perm::Lane::Task), params)
            }
            Some(perm::Lane::Session) => {
                use perm::PermissionPolicy;
                let policy = perm::load(crate::data_dir(), perm::Lane::Session);
                match perm::custom_tool_name(params) {
                    Some(name) if policy.allow(name) => perm::reply(&policy, params),
                    Some(name) => Reply::deny(&format!("工具未获授权: {name}")),
                    None => Reply::deny(crate::agent::tools::HEADLESS_TOOLS_DISABLED),
                }
            }
            None => Reply::deny(crate::agent::tools::HEADLESS_TOOLS_DISABLED),
        };
        if surface {
            if let Some(message) = &reply.denial {
                self.emit_denial(sid, message);
            }
        }
        reply.result
    }

    fn emit_denial(&self, sid: Option<&str>, message: &str) {
        let ev = json!({
            "type": "permission.denied",
            "data": {"message": message}
        });
        let guard = self.events.lock().unwrap();
        if let Some(sid) = sid {
            if let Some(events) = guard.get(sid) {
                let _ = events.tx.send(ev);
            }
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

pub(crate) fn kill_pid(pid: Option<u32>) {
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
    if let Some(bin) = std::env::var_os("RUMI_LLM_BIN") {
        return PathBuf::from(bin);
    }
    crate::config::llm_bin(&crate::data_dir_or_default())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("llm"))
}

fn gateway_config_for(command_only: bool) -> Result<Option<ChatConfig>, String> {
    if command_only {
        return Ok(None);
    }
    load_gateway_config_if_present()
}

fn resolve_spawn_bin(bin: &Path) -> Result<PathBuf, String> {
    let configured = std::env::var_os("RUMI_LLM_BIN").map(PathBuf::from);
    if configured.as_deref() == Some(bin) {
        return resolve_configured_bin(bin);
    }
    if is_single_name(bin) {
        return resolve_single_name_with_fallback(bin).ok_or_else(|| {
            format!(
                "在 PATH、登录 shell 与常见安装位置中未找到执行命令 `{}`。已尝试：{}。请检查 PATH，或运行 `rumi config llm` 配置模型后端。",
                bin.display(),
                attempted_locations(bin).join("；")
            )
        });
    }
    if is_executable_file(bin) {
        return Ok(bin.to_path_buf());
    }
    Err(format!(
        "找不到执行命令 `{}`。请检查路径是否存在且可执行。",
        bin.display()
    ))
}

fn resolve_configured_bin(bin: &Path) -> Result<PathBuf, String> {
    if is_single_name(bin) {
        return resolve_single_name_with_fallback(bin).ok_or_else(|| {
            format!(
                "拉不起 llm：RUMI_LLM_BIN=`{}` 在 PATH、登录 shell 与常见安装位置中未找到可执行文件。已尝试：{}。请检查该变量或 PATH，也可运行 `rumi config llm` 重新配置。",
                bin.display(),
                attempted_locations(bin).join("；")
            )
        });
    }
    if is_executable_file(bin) {
        return Ok(bin.to_path_buf());
    }
    Err(format!(
        "拉不起 llm：RUMI_LLM_BIN 指向的可执行文件不存在或不可执行：`{}`。请检查该路径，或移除该变量后运行 `rumi config llm`。",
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

/// turn log 限额作用在写入端的同一个目录：以本轮落盘位置为准，
/// 取不到才退回进程数据目录；不再用 `opts.cwd`（那是进程当前目录，与落盘位置无关）。
fn turn_log_data_dir(rec: &crate::agent::archive::Rec) -> PathBuf {
    crate::agent::archive::turn_log_dir(rec.turn_path())
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::data_dir_or_default)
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
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_injects_followup_mid_turn_and_confirms() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rumi-fu-inject-{}", rumi_core::protocol::nid()));
        let data = root.join("data");
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        crate::set_data(data.clone());
        // 假 headless 执行器：收到 immediate 追问就回显 user.message（与 copilot 行为一致），
        // 随后收尾。没有追问注入时它永远等不到 immediate，也就不会 idle。
        let script = root.join("fake_headless.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json
def read():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        line = line.decode().strip()
        if not line: break
        k, v = line.split(":", 1); h[k.strip().lower()] = v.strip()
    return json.loads(sys.stdin.buffer.read(int(h["content-length"])))
def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(("Content-Length: %d\r\n\r\n" % len(b)).encode() + b)
    sys.stdout.buffer.flush()
def ev(sid, t, d=None):
    send({"jsonrpc": "2.0", "method": "session.event",
          "params": {"sessionId": sid, "event": {"type": t, "data": d or {}}}})
sid = None
while True:
    m = read()
    if m is None: break
    meth, mid, p = m.get("method"), m.get("id"), m.get("params", {})
    if meth == "ping":
        send({"jsonrpc": "2.0", "id": mid, "result": {"message": "pong"}})
    elif meth == "session.create":
        sid = p["sessionId"]
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid}})
    elif meth == "session.send":
        send({"jsonrpc": "2.0", "id": mid, "result": {"messageId": "m"}})
        if p.get("mode") == "immediate":
            ev(sid, "user.message", {"content": p["prompt"]})
            ev(sid, "assistant.message", {"content": "OK"})
            ev(sid, "session.idle")
        else:
            ev(sid, "user.message", {"content": p["prompt"]})
            ev(sid, "assistant.turn_start")
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let job_id = format!("job-{}", rumi_core::protocol::nid());
        crate::agent::followup::push(&job_id, "fu-inject", "补充一条要求");
        let mut opts = Opts::for_test();
        opts.bin = script.clone();
        opts.kind = "plain";
        opts.allow_tools = true;
        opts.cwd = cwd.clone();
        opts.omit_rumi_mcp = true;
        opts.source_job_id = Some(job_id.clone());
        opts.prompt = "做一件事".into();
        let (tx, mut rx) = mpsc::channel(256);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let work = tokio::spawn(async move { run(opts, tx, cancel_rx).await });
        let mut injected = false;
        while let Some(ev) = rx.recv().await {
            if let Ev::ToolEvent { action, target, .. } = ev {
                if action == crate::agent::followup::INJECTED_ACTION {
                    assert_eq!(target, "fu-inject");
                    injected = true;
                }
            }
        }
        work.await.unwrap().expect("turn should finish");
        assert!(injected, "headless 引擎须注入追问并向 hub 确认 followup_injected");
        assert!(crate::agent::followup::drain(&job_id).is_empty(), "轮末收件箱不残留");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn room_mention_retries_plain_text_then_uses_the_structured_decision() {
        let mut calls = Vec::new();
        let decision = request_room_mention_decision(|retry| {
            calls.push(retry);
            std::future::ready(Ok(if retry {
                r#"{"kind":"reply","text":"当前没有发送入口。"}"#.into()
            } else {
                "当前没有发送入口。".into()
            }))
        })
        .await
        .unwrap();
        assert!(
            matches!(decision, RoomMentionDecision::Reply { text } if text == "当前没有发送入口。")
        );
        assert_eq!(calls, [false, true]);
    }

    #[tokio::test]
    async fn room_mention_does_not_retry_more_than_once_or_echo_raw_output() {
        let mut calls = Vec::new();
        let error = request_room_mention_decision(|retry| {
            calls.push(retry);
            std::future::ready(Ok("不应原样展示的正文".into()))
        })
        .await
        .err()
        .unwrap();
        assert!(error.contains("未执行"));
        assert!(!error.contains("不应原样展示的正文"));
        assert_eq!(calls, [false, true]);
    }

    #[test]
    fn direct_session_messages_keep_image_order_and_legacy_wire_bytes() {
        let system = "只读查询";
        let prompt = "截图里的 \"状态\"？\n请核对。";
        let images = [
            Image {
                mime_type: "image/png".into(),
                data: "AA==".into(),
            },
            Image {
                mime_type: "image/jpeg".into(),
                data: "AQI=".into(),
            },
        ];
        let legacy = json!([
            {"role": "system", "content": system},
            {"role": "user", "content": [
                {"type": "text", "text": prompt},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AQI="}}
            ]}
        ]);
        assert_eq!(
            serde_json::to_vec(&direct_session_messages(system, prompt, &images)).unwrap(),
            serde_json::to_vec(&legacy).unwrap()
        );
    }

    #[test]
    fn headless_finish_moves_final_answer_before_streamed_draft() {
        let mut acc = Acc {
            answer: "　最终答复\n".into(),
            streamed: "草稿".into(),
            ..Acc::default()
        };
        let buffer = acc.answer.as_ptr();
        let reply = crate::presentation::trim_owned(finish(&mut acc).unwrap());
        assert_eq!(reply, "最终答复");
        assert_eq!(reply.as_ptr(), buffer);
    }

    #[test]
    fn tool_receipt_keeps_elapsed_time_without_upgrading_unknown_results() {
        let mut acc = Acc::default();
        let mut events = Vec::new();
        for (start, success, exit, expected) in [
            (true, None, None, "未确认（"),
            (false, Some(false), None, "失败"),
            (false, Some(false), Some(0), "失败"),
            (false, Some(true), Some(2), "失败"),
            (false, None, Some(0), "完成"),
        ] {
            let run = tool_run(Some(&json!({"toolName": "bash"})));
            acc.tools.insert(
                "call".into(),
                ToolRun {
                    started: start.then(Instant::now),
                    ..run
                },
            );
            let mut data = json!({"toolCallId": "call"});
            if let Some(success) = success {
                data["success"] = json!(success);
            }
            if let Some(exit) = exit {
                data["shellExecution"] = json!({"exitCode": exit});
            }
            feed(
                &mut acc,
                &json!({"type": "tool.execution_complete", "data": data}),
                &mut events,
            );
            let result = events
                .drain(..)
                .find_map(|event| match event {
                    Ev::ToolEvent { result, .. } => Some(result),
                    _ => None,
                })
                .expect("tool receipt");
            if start {
                assert!(result
                    .strip_prefix(expected)
                    .and_then(|tail| tail.strip_suffix("ms）"))
                    .is_some_and(|ms| ms.parse::<u64>().is_ok()));
            } else {
                assert_eq!(result, expected);
            }
        }
    }

    #[test]
    fn adapter_display_fields_override_progress_heuristics() {
        let run = tool_run(Some(&json!({
            "toolName": "bash",
            "arguments": {"command": "figma export --frame 12"},
            "display": {"label": "Figma 导出", "keyword": "组件库", "path": "out/frame.png"},
        })));
        assert!(run.custom);
        assert_eq!(run.label, "Figma 导出");
        assert_eq!(run.keyword.as_deref(), Some("组件库"));
        assert_eq!(run.path.as_deref(), Some("out/frame.png"));
        let status = tool_status(&run, None, "正在跑命令中");
        assert!(status.contains("Figma 导出"), "{status}");
        assert!(status.contains("组件库"), "{status}");
    }

    #[test]
    fn invalid_display_falls_back_and_long_labels_truncate() {
        let run = tool_run(Some(&json!({
            "toolName": "view",
            "arguments": {"path": "a.rs"},
            "display": {"label": "token=abc", "keyword": 7},
        })));
        assert!(!run.custom);
        assert_eq!(run.label, "读取文件");
        let long = "很长的自定义动作名称".repeat(6);
        let run = tool_run(Some(&json!({"toolName": "bash", "display": {"label": long}})));
        assert!(run.custom);
        assert_eq!(run.label.chars().count(), 24);
        let absolute = tool_run(Some(&json!({
            "toolName": "bash",
            "display": {"label": "导出", "path": "/etc/passwd"},
        })));
        assert!(absolute.custom);
        assert!(absolute.path.is_none());
    }

    #[test]
    fn command_text_no_longer_infers_product_labels() {
        let chrome = tool_run(Some(&json!({
            "toolName": "bash",
            "arguments": {"command": "osascript -e 'tell application \"Google Chrome\" to execute javascript \"1\"'"},
        })));
        assert!(!chrome.custom);
        assert_eq!(chrome.label, "执行");
        assert_ne!(chrome.keyword.as_deref(), Some("Chrome"));
        let sql = tool_run(Some(&json!({
            "toolName": "sql",
            "arguments": {"query": "SELECT * FROM todos"},
        })));
        assert_eq!(sql.label, "数据操作");
    }

    #[test]
    fn adapter_contract_fixture_locks_tool_events_and_session_options() {
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/adapter-contract.json")).unwrap();
        for case in fixture["tool_events"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let data = case["event"].get("data");
            let run = tool_run(data);
            let expect = &case["expect"];
            assert_eq!(run.custom, expect["custom"].as_bool().unwrap(), "{name}");
            assert_eq!(run.label, expect["label"].as_str().unwrap(), "{name}");
            assert_eq!(run.keyword.as_deref(), expect["keyword"].as_str(), "{name}");
            assert_eq!(run.path.as_deref(), expect["path"].as_str(), "{name}");
            assert_eq!(
                tool_status(&run, None, tool_step(data)),
                expect["status"].as_str().unwrap(),
                "{name}"
            );
        }
        let sample = &fixture["session_options"];
        let dir = std::env::temp_dir().join(format!(
            "rumi-adapter-contract-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("agent-models.json"), sample["agent_models"].to_string()).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "workspace";
        opts.allow_tools = true;
        opts.session_options = Some(sample["session_options"].clone());
        let params = worker_params("sid", &opts, Some(&dir), None).unwrap();
        assert_eq!(params["model"], sample["expect_model"]);
        assert_eq!(params["extra"], sample["expect_extra"]);
        opts.session_options = None;
        assert_eq!(
            worker_params("sid", &opts, Some(&dir), None).unwrap()["model"],
            sample["fallback_model"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn conversation_exposes_only_configured_headless_custom_tools() {
        let mut opts = Opts::for_test();
        opts.allow_tools = true;
        opts.mcp_config = Some("configured MCP".into());
        let request = json!({
            "type": "external_tool.requested",
            "data": {"requestId": "request", "toolName": "rumi_task", "arguments": {}},
        });
        opts.asker = "alice".into();
        opts.history_key = "room".into();
        let access = task_read::Access::for_turn(&opts).unwrap();
        let denied = crate::security::perm::Policy::AllowList {
            patterns: vec![],
            shell: Vec::new(),
        };
        let allowed = crate::security::perm::Policy::AllowList {
            patterns: vec!["rumi_note".into(), "rumi_executor".into()],
            shell: Vec::new(),
        };
        for kind in ["chat", "foreground"] {
            opts.kind = kind;
            assert_eq!(
                turn_tool_params("test", &opts, &denied)["availableTools"],
                json!([])
            );
            let params = turn_tool_params("test", &opts, &allowed);
            assert_eq!(
                params["availableTools"],
                json!(["custom:rumi_note", "custom:rumi_executor"])
            );
            assert_eq!(params["tools"][1], crate::agent::tools::executor::definition());
            assert_eq!(headless_mcp_config(&opts), None);
        }
        for (kind, allowed) in [("custom-tool", true), ("mcp", false), ("shell", false)] {
            let request =
                json!({"data":{"permissionRequest":{"kind":kind,"toolName":task_read::NAME}}});
            assert_eq!(
                crate::security::perm::custom_tool_name(&request),
                allowed.then_some(task_read::NAME)
            );
        }
        let rejected = crate::agent::tools::handle_event("test", &request, None, Some(&access))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rejected["requestId"], "request");
        assert_eq!(rejected["result"]["resultType"], "failure");
        assert_eq!(
            rejected["result"]["textResultForLlm"],
            crate::agent::tools::HEADLESS_TOOLS_DISABLED
        );

        opts.kind = "workspace";
        assert!(headless_tools_enabled(&opts));
        assert_eq!(headless_mcp_config(&opts), Some("configured MCP"));
        assert!(turn_params("test", &opts).get("availableTools").is_none());
    }

    #[test]
    fn headless_preflight_reports_missing_task_allow_without_falling_back() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-workerone-permissions-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join(crate::config::CONFIG_FILE);
        std::fs::write(&config, r#"{"permissions":{"session":{"allow":["read"]}}}"#).unwrap();

        let mut opts = Opts::for_test();
        opts.kind = "workspace";
        opts.allow_tools = true;
        let error = headless_permissions_preflight(&opts, Some(&dir)).unwrap_err();
        assert!(error.contains(crate::config::CONFIG_FILE), "{error}");
        assert!(error.contains("task.allow"), "{error}");

        opts.kind = "chat";
        assert!(headless_permissions_preflight(&opts, Some(&dir)).is_ok());
        opts.kind = "continue";
        assert!(headless_permissions_preflight(&opts, Some(&dir)).is_err());

        std::fs::write(
            config,
            r#"{"permissions":{"session":{"allow":["read"]},"task":{"allow":["read"]}}}"#,
        )
        .unwrap();
        assert!(headless_permissions_preflight(&opts, Some(&dir)).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn configured_command_bypasses_the_gateway() {
        assert!(gateway_config_for(true).unwrap().is_none());
    }

    #[tokio::test]
    async fn gateway_does_not_replace_a_headless_resume_with_a_new_turn() {
        let config = ChatConfig {
            url: "not a URL".into(),
            ..ChatConfig::default()
        };
        let (tx, mut rx) = mpsc::channel(8);
        let (_cancel_tx, mut cancel) = watch::channel(false);
        let error = run_gateway_turn(&Opts::for_test(), &tx, &mut cancel, config, Some("saved"))
            .await
            .unwrap_err();
        assert!(error.contains("未新建会话"), "{error}");
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn cli_send_params_include_the_selected_executor_duty() {
        let mut opts = Opts::for_test();
        opts.kind = "task";
        opts.prompt = "继续核对交付".into();
        assert_eq!(send_params("existing", &opts, "")["prompt"], "继续核对交付");
        opts.duty = "只核对指定产物".into();
        let payload = send_params("existing", &opts, "");
        assert_eq!(payload["sessionId"], "existing");
        assert_eq!(
            payload["prompt"],
            "执行器职责：\n只核对指定产物\n\n继续核对交付"
        );
        opts.kind = "chat";
        let payload = send_params("existing", &opts, "");
        let prompt = payload["prompt"].as_str().unwrap();
        assert!(prompt.contains(crate::presentation::REPLY_STYLE));
        assert!(prompt.contains(crate::prompts::system::PROCESS_EVIDENCE));
        assert!(prompt.ends_with("继续核对交付"));
    }

    #[test]
    fn cli_send_params_include_only_matching_scoped_rules() {
        let notes =
            std::env::temp_dir().join(format!("rumi-cli-rules-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&notes).unwrap();
        for (scope, rule) in [
            ("workerone", "CODE_WORKER_RULE"),
            ("rumi", "RUMI_RULE"),
            ("global", "GLOBAL_RULE"),
            ("", "UNSCOPED_RULE"),
        ] {
            let name = if scope.is_empty() {
                "Rule-unscoped.md".to_string()
            } else {
                format!("Rule-{scope}-fixture.md")
            };
            std::fs::write(
                notes.join(name),
                format!("---\nscope: {scope}\nsummary: {rule}\n---\n## {rule}\n\nFixture.\n"),
            )
            .unwrap();
        }
        let mut opts = Opts::for_test();
        opts.runner = "*/test-device/workerone".into();
        opts.prompt = "fixture request".into();
        let rules = crate::prompts::system::rule_notes_block(
            &notes,
            &ChatConfig::default(),
            &opts.rules_scope,
            &crate::prompts::system::executor_scope(&opts.runner),
        );
        let payload = send_params("existing", &opts, &rules);
        let prompt = payload["prompt"].as_str().unwrap();
        assert!(prompt.contains("CODE_WORKER_RULE"));
        assert!(prompt.contains("GLOBAL_RULE"));
        assert!(!prompt.contains("RUMI_RULE"));
        assert!(!prompt.contains("UNSCOPED_RULE"));
        assert!(prompt.ends_with("fixture request"));
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn driver_keeps_side_voice_and_resume_engine_isolation() {
        let outside = std::env::temp_dir().join(format!(
            "rumi-engine-route-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "task";
        opts.allow_tools = true;
        opts.cwd = outside.clone();
        let default = Entry::Default.engine_route(&opts);
        let side = Entry::Side.engine_route(&opts);
        let voice = Entry::Voice("example").engine_route(&opts);
        assert_ne!(side.0, default.0);
        assert_ne!(side.0, voice.0);
        assert_eq!(side.1, None);
        // 不在仓库里：保持按原目录启动与隔离。
        assert_eq!(voice.1, Some(outside.clone()));
        assert_eq!(
            Entry::Resume {
                voice: "",
                session: "default-session"
            }
            .engine_route(&opts),
            default
        );
        assert_eq!(
            Entry::Resume {
                voice: "example",
                session: "voice-session"
            }
            .engine_route(&opts),
            voice
        );
        let full_voice_key = voice.0;
        opts.allow_tools = false;
        assert_ne!(
            Entry::Voice("example").engine_route(&opts).0,
            full_voice_key
        );
        opts.allow_tools = true;
        opts.command_args = Some(vec!["serve".into()]);
        let configured_key = Entry::Voice("example").engine_route(&opts).0;
        assert_ne!(configured_key, full_voice_key);
        opts.command_args = Some(vec!["other-mode".into()]);
        assert_ne!(Entry::Voice("example").engine_route(&opts).0, configured_key);
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn voice_engine_is_shared_across_worktrees_of_one_repo() {
        let root = std::env::temp_dir().join(format!(
            "rumi-voice-anchor-{}",
            rumi_core::protocol::nid()
        ));
        let repo = root.join("repo");
        let data = root.join("data");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&[
            "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "fixture",
        ]);
        let tree_a = crate::repo_policy::prepare_local_task_worktree(&repo, "card-a", &data).unwrap();
        let tree_b = crate::repo_policy::prepare_local_task_worktree(&repo, "card-b", &data).unwrap();

        let mut opts = Opts::for_test();
        opts.kind = "task";
        opts.allow_tools = true;
        opts.cwd = tree_a;
        let a = Entry::Voice("example").engine_route(&opts);
        opts.cwd = tree_b;
        let b = Entry::Voice("example").engine_route(&opts);
        assert_eq!(a.0, b.0, "同仓两个任务 worktree 必须共用引擎键");
        let spawn = a.1.clone().unwrap();
        assert_eq!(spawn.canonicalize().unwrap(), repo.canonicalize().unwrap(), "进程锚定主 checkout");
        assert_eq!(b.1, a.1);

        // 主 checkout 本身与 worktree 同键；续接走同一引擎。
        opts.cwd = repo.clone();
        let main = Entry::Voice("example").engine_route(&opts);
        assert_eq!(main.0, a.0);
        assert_eq!(
            Entry::Resume { voice: "example", session: "s" }.engine_route(&opts).0,
            a.0
        );

        // 另一个仓库不共用。
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let out = std::process::Command::new("git")
            .arg("-C").arg(&other).args(["init", "-b", "main"]).output().unwrap();
        assert!(out.status.success());
        opts.cwd = other;
        assert_ne!(Entry::Voice("example").engine_route(&opts).0, a.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_command_spawns_with_exact_argv_and_no_default_mcp() {
        let data = std::env::temp_dir().join(format!(
            "rumi-command-argv-{}",
            rumi_core::protocol::nid()
        ));
        let dir = data.join("executors/worker");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("worker.sh");
        std::fs::write(
            &script,
            r#"[ "$#" -eq 3 ] && [ "$1" = serve ] && [ "$2" = 'literal ; value' ] && [ -z "$3" ] || exit 7
IFS= read -r line || exit 8
response='{"jsonrpc":"2.0","id":1,"result":{}}'
printf 'Content-Length: %s\r\n\r\n%s' "${#response}" "$response"
while IFS= read -r line; do :; done
"#,
        )
        .unwrap();
        let argv = json!(["/bin/sh", script, "serve", "literal ; value", ""]);
        std::fs::write(
            dir.join("executor.json"),
            json!({"id":"worker","local":true,"command":argv}).to_string(),
        )
        .unwrap();
        let probe = crate::executor::test_runtime(&data, "worker").await.unwrap();
        assert_eq!(probe["executed"], false);
        assert_eq!(probe["transport_argv"], argv);
        let command = crate::executor::execution_command(&data, "worker")
            .unwrap()
            .unwrap();
        let mut opts = Opts::for_test();
        opts.bin = command.bin;
        opts.command_args = command.args;
        opts.omit_rumi_mcp = !command.inherit_mcp;
        opts.allow_tools = true;
        opts.kind = "task";
        opts.mcp_config = Some("fixture-mcp-must-not-be-injected".into());
        let engine = Engine::spawn(&opts.bin, None, Some(&dir), HeadlessLaunch::from(&opts))
            .await;
        if let Ok(engine) = &engine {
            engine.kill();
        }
        std::fs::remove_dir_all(&data).unwrap();
        engine.unwrap();
    }

    #[tokio::test]
    async fn gateway_model_routing_reuses_connection_and_reads_current_key() {
        use axum::extract::ConnectInfo;
        use reqwest::header::{HeaderMap, AUTHORIZATION};
        use std::net::SocketAddr;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (requests, mut observed) = mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(
                move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                      headers: HeaderMap,
                      axum::Json(body): axum::Json<Value>| {
                    let requests = requests.clone();
                    async move {
                        requests
                            .send((peer, headers[AUTHORIZATION].clone()))
                            .unwrap();
                        axum::Json(json!({"choices": [{"message": {"content": body["model"]}}]}))
                    }
                },
            ),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        let key = std::env::temp_dir().join(format!(
            "rumi-model-routing-{}-{}.key",
            std::process::id(),
            rumi_core::protocol::nid()
        ));
        let (tx, _rx) = mpsc::channel(16);
        let (_cancel_tx, mut cancel) = watch::channel(false);
        let mut results = Vec::new();
        for (index, (kind, routes)) in [
            ("chat", json!({"session": "fast"})),
            (
                "foreground",
                json!({"session": "fast", "background": "strong"}),
            ),
            ("workspace", json!({"session": "fast", "background": "strong"})),
            ("continue", json!({"background": "strong"})),
            ("workspace", json!({"session": "fast"})),
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&key, format!("mock-key-{index}")).unwrap();
            let config = serde_json::from_value(json!({
                "url": url, "model": "default", "key_file": key, "model_routing": routes
            }))
            .unwrap();
            let mut opts = Opts::for_test();
            opts.kind = kind;
            results.push(run_gateway_turn(&opts, &tx, &mut cancel, config, None).await);
        }
        std::fs::remove_file(key).unwrap();
        server.abort();
        assert_eq!(
            results.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
            ["fast", "fast", "strong", "strong", "default"]
        );
        let mut connections = std::collections::HashSet::new();
        for index in 0..5 {
            let (peer, auth) = observed.try_recv().unwrap();
            assert_eq!(auth.to_str().unwrap(), format!("Bearer mock-key-{index}"));
            connections.insert(peer);
        }
        assert!(observed.try_recv().is_err());
        assert_eq!(connections.len(), 1);
    }

    #[test]
    fn session_options_override_pinned_model() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-session-params-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("agent-models.json"), r#"{"default":"pinned-model"}"#).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "workspace";
        opts.allow_tools = true;
        opts.session_options = Some(json!({"model":"vendor/model-x","extra":{"a":1}}));
        let params = worker_params("sid", &opts, Some(&dir), None).unwrap();
        assert_eq!(params["model"], json!("vendor/model-x"));
        assert_eq!(params["extra"], json!({"a":1}));
        opts.session_options = None;
        assert_eq!(
            worker_params("sid", &opts, Some(&dir), None).unwrap()["model"],
            json!("pinned-model")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gateway_model_routing_rejects_bad_route_values_and_keys() {
        let config: ChatConfig =
            serde_json::from_value(json!({"model_routing": {"background": " "}})).unwrap();
        assert!(config
            .model_routing
            .validate()
            .unwrap_err()
            .contains("model_routing.background"));
        assert!(serde_json::from_value::<ChatConfig>(
            json!({"model_routing": {"foreground": "fast"}})
        )
        .is_err());
    }
}
