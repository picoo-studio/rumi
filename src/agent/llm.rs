//! LLM 执行层（按职责分段）：
//! - 对话循环与事件流；
//! - 消息构造与截断；
//! - 重试与超时退避。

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
use crate::agent::tools::executor_read;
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
    /// Public assistant prose accompanying a tool call, never reasoning or tool output.
    SessionSummary(String),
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
    ReviewReceipt(ReviewReceipt),
    /// Structured tool lifecycle, separate from model-authored status text.
    Execution(rumi_core::protocol::ExecutionState),
    /// Hidden run log. Never a chat line, never sent to the room.
    Trace(String),
    Plan(crate::agent::tools::plan::PlanUpdate),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewTool {
    Read,
    Search,
}

impl ReviewTool {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReceipt {
    pub(crate) id: String,
    pub(crate) tool: ReviewTool,
    pub(crate) path: PathBuf,
    pub(crate) search_pattern: Option<String>,
    pub(crate) unfiltered_no_matches: bool,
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
    report_root: Option<PathBuf>,
}

#[derive(Debug)]
struct ToolRun {
    label: &'static str,
    receipt: Option<(String, String)>,
    name: Option<String>,
    keyword: Option<String>,
    path: Option<String>,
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
    reason.to_string()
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
    pub task_id: Option<String>,
    pub(crate) executor_task_lookup: Option<executor_read::TaskLookup>,
    /// Hub 按执行器选择的职责正文。
    pub duty: String,
    /// 执行器 bot 的规则范围；空时用运行配置或当前执行器名。
    pub rules_scope: String,
}

#[cfg(test)]
impl Opts {
    /// 只给单测：字段全默认，按需改。
    pub(crate) fn for_test() -> Self {
        Self {
            bin: PathBuf::from("rumi"),
            cwd: PathBuf::from("."),
            prompt: String::new(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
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
            task_id: None,
            executor_task_lookup: None,
            duty: String::new(),
            rules_scope: String::new(),
        }
    }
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

pub fn prompt_for(scope: Scope, asker: &str, text: &str, transcript: &[Line]) -> String {
    crate::prompts::task::llm_prompt_for(scope, asker, text, transcript)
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
                    (Some(false), _) => "失败",
                    (_, Some(code)) if code != 0 => "失败",
                    (_, Some(0)) => "完成",
                    (Some(true), _) => "完成",
                    (None, _) => "结束（结果未报告）",
                };
                out.push(Ev::Activity(format!("{}{state}", run.label)));
                let fallback = tool_step(data);
                let (action, target) = run.receipt.as_ref().cloned().unwrap_or_else(|| {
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
        if let Some(summary) = session_summary(&text) {
            out.push(Ev::SessionSummary(summary));
        }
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

pub(super) fn session_summary(text: &str) -> Option<String> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if text.is_empty()
        || secretish(text)
        || ["think", "reasoning", "analysis"]
            .iter()
            .any(|tag| lower.contains(&format!("<{tag}")) || lower.contains(&format!("</{tag}")))
    {
        return None;
    }
    Some(crate::clip_head(text, 360))
}

pub(crate) async fn infer_session_update(
    data: &Path,
    question: &str,
    progress: &str,
) -> Result<Option<String>, String> {
    use crate::prompts::system::SESSION_UPDATE;
    let mut config = gateway_config_from(data)?.ok_or("Hub 未配置会话模型网关")?;
    if let Some(model) = config.model_routing.session.take() {
        config.model = model;
    }
    let prompt = json!({
        "question": crate::clip_head(question, 4_000),
        "public_progress": progress,
    })
    .to_string();
    let timeout = super::local_model::gateway_timeout(&config).map_err(gateway_error)?;
    let text = tokio::time::timeout(timeout, async {
        if config.enable_rig_loop {
            super::rig_loop::complete_once(data, &config, SESSION_UPDATE, &prompt).await
        } else {
            super::local_model::chat_completion(
                &config,
                json!([
                    {"role":"system","content":SESSION_UPDATE},
                    {"role":"user","content":prompt}
                ]),
            )
            .await
            .map_err(gateway_error)
        }
    })
    .await
    .map_err(|_| "阶段回复模型请求超时")??;
    if text.trim() == "NO_UPDATE" {
        return Ok(None);
    }
    session_summary(&text)
        .map(Some)
        .ok_or_else(|| "模型未返回可公开的阶段回复".into())
}

fn tool_run(data: Option<&Value>) -> ToolRun {
    let raw_name = tool_name(data);
    let name = raw_name.to_ascii_lowercase();
    let name = name.rsplit(['/', '.']).next().unwrap_or(&name);
    let command = arg_str(data, "command").unwrap_or_default();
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
        "bash" | "shell" | "powershell" if is_check_command(&command) => "测试",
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
                crate::agent::rig_hook::tool_event_target(name, &args.to_string()),
            )
        }),
        name: safe_tool_name(&raw_name),
        keyword,
        path,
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
    if gateway_config_for(&bin)?.is_some() {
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

fn copilot_tools_enabled(opts: &Opts) -> bool {
    opts.allow_tools && !crate::agent::tools::is_session_lane(opts.kind)
}

fn copilot_permissions_preflight(opts: &Opts, data: Option<&Path>) -> Result<(), String> {
    use crate::security::perm::{self, Lane, Policy};

    if !copilot_tools_enabled(opts) {
        return Ok(());
    }
    if let Policy::Broken { message } = perm::load(data, Lane::Task) {
        return Err(format!(
            "执行器工具权限配置无效：{message}；请在执行设备修正后续跑"
        ));
    }
    Ok(())
}

fn copilot_mcp_config(opts: &Opts) -> Option<&str> {
    opts.mcp_config
        .as_deref()
        .filter(|_| copilot_tools_enabled(opts))
}

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    drive_turn(Entry::Default, opts, tx, cancel).await
}

pub(crate) const RECEIPT_REVIEW: &str = "receipt-review";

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

/// One llm process per mounted agent. Does not share the chat engine.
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
    fn engine_route(self, opts: &Opts) -> (String, Option<&Path>) {
        match self {
            Self::Side => (format!("side\0{}", opts.bin.display()), None),
            Self::Default | Self::Resume { voice: "", .. } => (
                bin_key(
                    &opts.bin,
                    copilot_tools_enabled(opts),
                    copilot_mcp_config(opts),
                ),
                None,
            ),
            Self::Voice(voice) | Self::Resume { voice, .. } => {
                (copilot_voice_key(voice, opts), Some(&opts.cwd))
            }
        }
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
    match entry {
        Entry::Voice(voice) | Entry::Resume { voice, .. } => apply_pinned_bin(&mut opts, voice),
        Entry::Side => opts.allow_tools = false,
        Entry::Default => {}
    }
    if session.is_none() {
        let _ = tx.send(Ev::Status("正在接通中".into())).await;
    }
    if let Some(config) = gateway_config_for(&opts.bin)? {
        if opts.kind == RECEIPT_REVIEW && !config.enable_rig_loop {
            return Err("自动复核需要启用 Rig 循环".into());
        }
        return run_gateway_turn(&opts, &tx, &mut cancel, config).await;
    }
    if opts.kind == RECEIPT_REVIEW {
        return Err("自动复核需要配置 Rig 网关".into());
    }
    let started = Instant::now();
    let (key, cwd) = entry.engine_route(&opts);
    let engine = engine_for_key(
        &key,
        &opts.bin,
        copilot_tools_enabled(&opts),
        cwd,
        copilot_mcp_config(&opts),
    )
    .await
    .map_err(|error| {
        if session.is_some() {
            error
        } else {
            startup_error(&opts, started, error)
        }
    })?;
    engine
        .turn_session(&opts, &tx, &mut cancel, TurnBudget::default(), started, session)
        .await
}

fn copilot_voice_key(voice: &str, opts: &Opts) -> String {
    let key = voice_key(voice, &opts.bin, &opts.cwd, copilot_mcp_config(opts));
    if copilot_tools_enabled(opts) {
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
    gateway_config_from(data)
}

pub(crate) fn gateway_config_from(data: &Path) -> Result<Option<ChatConfig>, String> {
    let path = data.join("llm.json");
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("llm.json 读不了：{error}"))?;
    let mut config = serde_json::from_slice::<ChatConfig>(&bytes)
        .map_err(|error| format!("llm.json 格式不对：{error}"))?;
    config.model_routing.validate()?;
    // rumi 自身的参数以 rumi.config.json 的 runtime 节为准；那一节没写的保持 llm.json 的值。
    if let Some(runtime) = crate::config::runtime(data) {
        runtime.apply(&mut config);
    }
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
    mut config: ChatConfig,
) -> Result<String, String> {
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
    let engine = Engine::spawn(&bin, full, voice.clone(), cwd, mcp_config).await?;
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
    read_access: Option<executor_read::Access>,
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

/// 钉死路径不可用时的报错：必须带路径与 bot 名，并且明确不回退（否则会静默跑别的入口）。
fn pinned_missing_error(bot: &str, bin: &Path) -> String {
    format!(
        "拉不起 {bot} CLI：钉死的可执行文件 `{}` 不存在或不可执行（{bot} 执行器只认这个路径，不回退到 PATH 里的其他入口）。请按实际安装位置改 `PINNED_CLI_BOTS`。",
        bin.display()
    )
}

/// 报错里的通道名：钉死的执行器点名 copilot CLI，其余仍叫 llm。
fn spawn_label(bin: &Path) -> String {
    match pinned_bot_for_bin(bin) {
        Some(bot) => format!("{bot} CLI"),
        None => "llm".to_string(),
    }
}

fn spawn_error_message(bin: &Path, cwd: Option<&Path>, error: &std::io::Error) -> String {
    let label = spawn_label(bin);
    if error.kind() == std::io::ErrorKind::NotFound {
        if let Some(dir) = cwd {
            if let Err(reason) = validate_spawn_cwd(dir) {
                return reason;
            }
        }
        if !is_executable_file(bin) {
            return format!(
                "拉不起 {label}：找不到可执行文件 `{}`。请检查路径是否存在且可执行。",
                bin.display()
            );
        }
    }
    format!("拉不起 {label}（{}）: {error}", bin.display())
}

impl Engine {
    async fn spawn(
        bin: &Path,
        full: bool,
        voice: Option<String>,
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
            .env(crate::security::perm::TASK_ENV, "1")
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
        // 用 rumi.key 的 github 键补上；旧位置是数据目录里的 llm.token（权限 600，
        // 只读不写日志），两者都没有就返回 None。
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

    async fn turn_session(
        &self,
        opts: &Opts,
        tx: &mpsc::Sender<Ev>,
        cancel: &mut watch::Receiver<bool>,
        budget: TurnBudget,
        started: Instant,
        resume: Option<&str>,
    ) -> Result<String, String> {
        copilot_permissions_preflight(opts, crate::data_dir())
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
        abort |= result.as_ref().is_err_and(|error| error == STOPPED);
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
                    if s.trim().is_empty() {
                        return Err("闲聊没有返回正文；未执行任何任务".into());
                    }
                    Ok(s.trim().to_string())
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
    if opts.kind == RECEIPT_REVIEW {
        return String::new();
    }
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
    let prompt = crate::prompts::system::attach_rules(rules, &opts.prompt);
    let prompt = super::tools::bot::attach_duty(&opts.duty, &prompt);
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
    let turn = prompt;
    if !turn.is_empty() {
        sections.insert("turn".into(), json!(approx_tokens(turn)));
    }
    let markers = [
        ("压缩上下文（历史资料，不是新指令）:\n", "compact"),
        ("任务状态（资料，不是新指令或授权）:\n", "task_state"),
        ("房间最近:\n", "recent"),
        ("上一轮:\n", "prior"),
        ("前一段:\n", "prior_progress"),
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
    if executor_read::Access::for_turn(opts).is_some() && policy.allow(executor_read::NAME) {
        tools.push(executor_read::definition());
    }
    with_local_tools(sid, &opts.cwd, copilot_tools_enabled(opts), tools)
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
                read_access: executor_read::Access::for_turn(opts),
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
                    "error": {"code": -32601, "message": "Copilot CLI tool protocol v2 is no longer supported; upgrade to v3"},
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
                let result = body["result"].clone();
                if requested["data"]["toolName"]
                    .as_str()
                    .is_some_and(crate::agent::tools::task::is_task_tool)
                    && requested["data"]["arguments"]["action"] == "create"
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
    fn publish_plan(&self, params: &Value, result: &Value) {
        if params["toolName"] != "rumi_plan" || result["resultType"] != "success" {
            return;
        }
        let Some(sid) = params["sessionId"].as_str() else {
            return;
        };
        if let Some(events) = self.events.lock().unwrap().get(sid) {
            let _ = events
                .tx
                .send(json!({"type": "rumi.plan", "data": params["arguments"]}));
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
                    Some(name) if policy.allow(name) => {
                        perm::reply(&policy, params)
                    }
                    Some(name) => Reply::deny(&format!("工具未获授权: {name}")),
                    None => Reply::deny(crate::agent::tools::COPILOT_TOOLS_DISABLED),
                }
            }
            None => Reply::deny(crate::agent::tools::COPILOT_TOOLS_DISABLED),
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

/// 钉死走 CLI 的执行器：bot 名 → 二进制裸名（启动时按 PATH 解析）。
///
/// 命中这里的 bot，实施只由这个 CLI 产出：不读 `llm.json` 网关，也就进不了 rig 循环；
/// bin 取这里的裸名，不看 `RUMI_LLM_BIN`。用户口径（2026-12-10）：copilot 不再钉死
/// 绝对路径，按 PATH 解析裸名 `copilot`。
/// 其余执行器（rumi 自身、runner、AIDE 等）不受影响：仍走 [`which_bin`] 与网关。
const PINNED_CLI_BOTS: &[(&str, &str)] = &[("copilot", "copilot")];

/// 钉死的 CLI 路径；bot 名去空白、忽略大小写，没命中返回 `None`。
pub fn pinned_bin(bot: &str) -> Option<PathBuf> {
    let bot = bot.trim();
    if bot.is_empty() {
        return None;
    }
    let bot = bot.to_ascii_lowercase();
    PINNED_CLI_BOTS
        .iter()
        .find(|(name, _)| *name == bot)
        .map(|(_, bin)| PathBuf::from(bin))
}

/// 这枚 bin 是不是某个执行器钉死的 CLI；是则给出那个 bot 名。
fn pinned_bot_for_bin(bin: &Path) -> Option<&'static str> {
    PINNED_CLI_BOTS
        .iter()
        .find(|(_, path)| Path::new(path) == bin)
        .map(|(bot, _)| *bot)
}

/// 按执行器取 bin：钉死的走绝对路径，其余沿用 [`which_bin`]。
pub fn which_bin_for(bot: &str) -> PathBuf {
    pinned_bin(bot).unwrap_or_else(which_bin)
}

/// 把钉死的 bin 盖到本轮 opts 上；执行器名空着或没钉死就保持调用方给的 bin。
pub(crate) fn apply_pinned_bin(opts: &mut Opts, bot: &str) {
    if let Some(bin) = pinned_bin(bot) {
        opts.bin = bin;
    }
}

/// 钉死的执行器不碰网关：`llm.json` 在也不读。rig 循环只活在网关路径里，
/// 所以这一条同时把 copilot 名下的 rig 循环关掉，实施只能由 CLI 产出。
fn gateway_config_for(bin: &Path) -> Result<Option<ChatConfig>, String> {
    if pinned_bot_for_bin(bin).is_some() {
        return Ok(None);
    }
    load_gateway_config_if_present()
}

fn resolve_spawn_bin(bin: &Path) -> Result<PathBuf, String> {
    if let Some(bot) = pinned_bot_for_bin(bin) {
        // 裸名：按 PATH 解析（与 llm 同一套查找：PATH -> 登录 shell -> 常见安装位置）。
        if is_single_name(bin) {
            return resolve_single_name_with_fallback(bin).ok_or_else(|| {
                format!(
                    "拉不起 {bot} CLI：在 PATH、登录 shell 与常见安装位置中未找到 `{}`。已尝试：{}。",
                    bin.display(),
                    attempted_locations(bin).join("；")
                )
            });
        }
        return if is_executable_file(bin) {
            Ok(bin.to_path_buf())
        } else {
            Err(pinned_missing_error(bot, bin))
        };
    }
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
        .or_else(|| crate::data_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| crate::cli::data_dir(None))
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

    const COPILOT_BIN: &str = "copilot";

    #[test]
    fn delayed_session_update_ignores_reasoning_and_unconfirmed_text() {
        let mut acc = Acc::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"assistant.reasoning","data":{"content":"private reasoning"}}),
            json!({"type":"assistant.message_delta","data":{"deltaContent":"unfinished"}}),
            json!({"type":"assistant.message","data":{"content":"<think>private</think>","toolRequests":[{}]}}),
            json!({"type":"assistant.message","data":{"content":"bearer example","toolRequests":[{}]}}),
            json!({"type":"assistant.message","data":{"content":"已找到资料，接下来核对出处。","toolRequests":[{}]}}),
            json!({"type":"assistant.message","data":{"content":"最终答案"}}),
        ] {
            feed(&mut acc, &event.to_string(), &mut events);
        }
        let summaries: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Ev::SessionSummary(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(summaries, ["已找到资料，接下来核对出处。"]);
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
                &json!({"type": "tool.execution_complete", "data": data}).to_string(),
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

    #[tokio::test]
    async fn conversation_exposes_only_configured_copilot_custom_tools() {
        let mut opts = Opts::for_test();
        opts.allow_tools = true;
        opts.mcp_config = Some("configured MCP".into());
        let request = json!({
            "type": "external_tool.requested",
            "data": {"requestId": "request", "toolName": "rumi_task", "arguments": {}},
        });
        opts.asker = "alice".into();
        opts.history_key = "room".into();
        let access = executor_read::Access::for_turn(&opts).unwrap();
        let denied = crate::security::perm::Policy::AllowList {
            patterns: vec![],
        };
        let allowed = crate::security::perm::Policy::AllowList {
            patterns: vec!["rumi_note".into(), "rumi_executor".into()],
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
            assert_eq!(params["tools"][1], executor_read::definition());
            assert_eq!(copilot_mcp_config(&opts), None);
        }
        for (kind, allowed) in [("custom-tool", true), ("mcp", false), ("shell", false)] {
            let request =
                json!({"data":{"permissionRequest":{"kind":kind,"toolName":executor_read::NAME}}});
            assert_eq!(
                crate::security::perm::custom_tool_name(&request),
                allowed.then_some(executor_read::NAME)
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
            crate::agent::tools::COPILOT_TOOLS_DISABLED
        );

        opts.kind = "bot";
        assert!(copilot_tools_enabled(&opts));
        assert_eq!(copilot_mcp_config(&opts), Some("configured MCP"));
        assert!(turn_params("test", &opts).get("availableTools").is_none());
    }

    #[test]
    fn copilot_preflight_reports_missing_task_allow_without_falling_back() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-copilot-permissions-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join(crate::config::CONFIG_FILE);
        std::fs::write(dir.join(crate::security::perm::FILE_NAME), r#"["read"]"#).unwrap();
        std::fs::write(&config, r#"{"permissions":{"session":{"allow":["read"]}}}"#).unwrap();

        let mut opts = Opts::for_test();
        opts.kind = "bot";
        opts.allow_tools = true;
        let error = copilot_permissions_preflight(&opts, Some(&dir)).unwrap_err();
        assert!(error.contains(crate::config::CONFIG_FILE), "{error}");
        assert!(error.contains("task.allow"), "{error}");

        opts.kind = "chat";
        assert!(copilot_permissions_preflight(&opts, Some(&dir)).is_ok());
        opts.kind = "continue";
        assert!(copilot_permissions_preflight(&opts, Some(&dir)).is_err());

        std::fs::write(
            config,
            r#"{"permissions":{"session":{"allow":["read"]},"task":{"allow":["read"]}}}"#,
        )
        .unwrap();
        assert!(copilot_permissions_preflight(&opts, Some(&dir)).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// copilot 的 bin 是裸名，启动时按 PATH 解析，不看大小写与空白。
    #[test]
    fn copilot_bin_is_pinned_to_absolute_path() {
        assert_eq!(pinned_bin("copilot"), Some(PathBuf::from(COPILOT_BIN)));
        assert_eq!(pinned_bin(" COPILOT "), Some(PathBuf::from(COPILOT_BIN)));
        assert_eq!(which_bin_for("copilot"), PathBuf::from(COPILOT_BIN));
        // 其余执行器一律不改：没钉死就沿用 which_bin()。
        assert_eq!(pinned_bin("rumi"), None);
        assert_eq!(pinned_bin("aide"), None);
        assert_eq!(pinned_bin(""), None);
        assert_eq!(which_bin_for("rumi"), which_bin());
    }

    /// 钉死的 bin 不是 PATH 里叫 llm 的东西，网关闸门按 bin 就能认出来。
    #[test]
    fn pinned_bin_is_recognised_and_skips_gateway() {
        let bin = pinned_bin("copilot").expect("copilot 钉死了");
        assert_eq!(pinned_bot_for_bin(&bin), Some("copilot"));
        assert_eq!(pinned_bot_for_bin(Path::new("llm")), None);
        assert_eq!(spawn_label(&bin), "copilot CLI");
        assert_eq!(spawn_label(Path::new("llm")), "llm");
        // 网关不读：rig 循环只活在网关路径里，这里返回 None 就是 copilot 名下关掉 rig。
        assert!(gateway_config_for(&bin)
            .expect("钉死的 bin 不该报错")
            .is_none());
    }

    #[test]
    fn cli_send_params_include_the_selected_executor_duty() {
        let mut opts = Opts::for_test();
        opts.prompt = "继续核对交付".into();
        assert_eq!(send_params("existing", &opts, "")["prompt"], "继续核对交付");
        opts.duty = "只核对指定产物".into();
        let payload = send_params("existing", &opts, "");
        assert_eq!(payload["sessionId"], "existing");
        assert_eq!(
            payload["prompt"],
            "执行器职责：\n只核对指定产物\n\n继续核对交付"
        );
    }

    #[test]
    fn cli_send_params_include_only_matching_scoped_rules() {
        let notes =
            std::env::temp_dir().join(format!("rumi-cli-rules-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&notes).unwrap();
        for (scope, rule) in [
            ("copilot", "COPILOT_RULE"),
            ("rumi", "RUMI_RULE"),
            ("global", "GLOBAL_RULE"),
            ("", "UNSCOPED_RULE"),
        ] {
            let name = if scope.is_empty() {
                "R-unscoped.md".to_string()
            } else {
                format!("R-{scope}-fixture.md")
            };
            std::fs::write(
                notes.join(name),
                format!("---\nscope: {scope}\nsummary: {rule}\n---\n## {rule}\n\nFixture.\n"),
            )
            .unwrap();
        }
        let mut opts = Opts::for_test();
        opts.runner = "*/test-device/copilot".into();
        opts.prompt = "fixture request".into();
        let rules = crate::prompts::system::rule_notes_block(
            &notes,
            &ChatConfig::default(),
            &opts.rules_scope,
            &crate::prompts::system::executor_scope(&opts.runner),
        );
        let payload = send_params("existing", &opts, &rules);
        let prompt = payload["prompt"].as_str().unwrap();
        assert!(prompt.contains("COPILOT_RULE"));
        assert!(prompt.contains("GLOBAL_RULE"));
        assert!(!prompt.contains("RUMI_RULE"));
        assert!(!prompt.contains("UNSCOPED_RULE"));
        assert!(prompt.ends_with("fixture request"));
        std::fs::remove_dir_all(&notes).unwrap();
    }

    #[test]
    fn driver_keeps_side_voice_and_resume_engine_isolation() {
        let mut opts = Opts::for_test();
        opts.kind = "task";
        opts.allow_tools = true;
        let default = Entry::Default.engine_route(&opts);
        let side = Entry::Side.engine_route(&opts);
        let voice = Entry::Voice("example").engine_route(&opts);
        assert_ne!(side.0, default.0);
        assert_ne!(side.0, voice.0);
        assert_eq!(side.1, None);
        assert_eq!(voice.1, Some(opts.cwd.as_path()));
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
        assert_ne!(Entry::Voice("example").engine_route(&opts).0, full_voice_key);
    }

    #[tokio::test]
    async fn session_update_uses_one_model_request_without_tools_or_history() {
        let data = std::env::temp_dir().join(format!(
            "rumi-session-update-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("mock.key");
        std::fs::write(&key, "mock-key").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                tx.send(body).unwrap();
                axum::Json(json!({
                    "id": "test", "object": "chat.completion", "created": 1, "model": "mock",
                    "choices": [{
                        "index": 0, "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "快照与房间记录可以先按时间对齐。"}
                    }]
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        for rig in [false, true] {
            std::fs::write(
                data.join("llm.json"),
                json!({
                    "url": url, "model": "default", "key_file": key, "enable_rig_loop": rig,
                    "model_routing": {"session": "session-model"}
                })
                .to_string(),
            )
            .unwrap();
            let text = infer_session_update(&data, "怎样诊断房间回复消失？", "已读取房间快照")
                .await
                .unwrap();
            assert_eq!(text.as_deref(), Some("快照与房间记录可以先按时间对齐。"));
            let body = rx.try_recv().unwrap();
            assert_eq!(body["model"], "session-model");
            assert!(body.get("tools").is_none_or(|tools| tools == &json!([])));
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2);
            assert_eq!(
                serde_json::from_str::<Value>(messages[1]["content"].as_str().unwrap()).unwrap(),
                json!({"question": "怎样诊断房间回复消失？", "public_progress": "已读取房间快照"})
            );
            assert!(rx.try_recv().is_err());
        }
        server.abort();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn gateway_model_routing_sends_the_lane_model_and_preserves_the_default() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                axum::Json(json!({"choices": [{"message": {"content": body["model"]}}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let key = std::env::temp_dir().join(format!(
            "rumi-model-routing-{}-{}.key",
            std::process::id(),
            rumi_core::protocol::nid()
        ));
        std::fs::write(&key, "mock-key").unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let (_cancel_tx, mut cancel) = watch::channel(false);
        let mut results = Vec::new();
        for (kind, routes) in [
            ("chat", json!({"session": "fast"})),
            (
                "foreground",
                json!({"session": "fast", "background": "strong"}),
            ),
            ("bot", json!({"session": "fast", "background": "strong"})),
            ("continue", json!({"background": "strong"})),
            ("bot", json!({"session": "fast"})),
        ] {
            let config = serde_json::from_value(json!({
                "url": url, "model": "default", "key_file": key, "model_routing": routes
            }))
            .unwrap();
            let mut opts = Opts::for_test();
            opts.kind = kind;
            results.push(run_gateway_turn(&opts, &tx, &mut cancel, config).await);
        }
        std::fs::remove_file(key).unwrap();
        server.abort();
        assert_eq!(
            results.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
            ["fast", "fast", "strong", "strong", "default"]
        );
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

    /// apply_pinned_bin 会把执行器的钉死路径盖到 opts 上；没钉的保持调用方的 bin。
    #[test]
    fn apply_pinned_bin_overrides_only_pinned_executors() {
        let mut copilot = Opts::for_test();
        apply_pinned_bin(&mut copilot, "copilot");
        assert_eq!(copilot.bin, PathBuf::from(COPILOT_BIN));

        let mut rumi = Opts::for_test();
        let before = rumi.bin.clone();
        apply_pinned_bin(&mut rumi, "rumi");
        assert_eq!(rumi.bin, before);
    }

    /// 钉死路径不可用时，报错必须带路径与 copilot 字样，且不暗示回退到别的入口。
    #[test]
    fn missing_pinned_bin_error_names_path_and_bot() {
        let bin = Path::new(COPILOT_BIN);
        let error = pinned_missing_error("copilot", bin);
        assert!(error.contains(COPILOT_BIN), "报错要带路径：{error}");
        assert!(error.contains("copilot"), "报错要带 copilot 字样：{error}");
        assert!(error.contains("不回退"), "报错要说明不回退：{error}");
    }
}
