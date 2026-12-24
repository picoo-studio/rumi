//! Rumi agent 回合入口：Rig 模型网关是唯一本地执行后端，统一输出回合事件。
//! Hub 任务派单不在此处；网关配置由 `model_gateway` 管理，模型调用统一交给 `rumi-runtime`（Rig）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::agent::model_gateway::{self, ChatConfig};
use crate::agent::tools::task_read;
use crate::security::log_redaction::gateway_log;
use rumi_core::protocol::{Image, Line, Scope, STOPPED};

pub(crate) const STARTUP_FAILED: &str = "llm 未就绪，任务未发送：";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    /// Live indicator. The room shows this on the spinner, not as a chat line.
    Status(String),
    Replace(String),
    /// 已确认还会继续工作的公开说明；不是草稿、推理或工具日志。
    Milestone(String),
    /// User-facing prose from a tool-calling completion, separate from reasoning and the final reply.
    SessionProgress(String),
    /// Safe, structured summary of a completed tool call for task history.
    ToolEvent {
        action: String,
        target: String,
        result: String,
    },
    /// Structured tool lifecycle, separate from model-authored status text.
    Execution(rumi_core::protocol::ExecutionState),
}

#[derive(Default)]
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
    pub(crate) session_mcp_data: Option<PathBuf>,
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


pub(crate) const EXECUTION_TOOLS_REQUIRED: &str =
    "RUMI_EXECUTION_TOOLS_REQUIRED：目标执行席位未开启工具能力";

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

pub(crate) fn safe_tool_name(name: &str) -> Option<String> {
    (!name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-/".contains(&b))
        && !secretish(name))
    .then(|| name.to_string())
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
            session_mcp_data: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: String::new(),
            history_peer: String::new(),
            asker: String::new(),
            runner: String::new(),
            task_id: None,
            executor_task_lookup: None,
            executor_action_prepare: None,
            duty: String::new(),
            rules_scope: String::new(),
            session_options: None,
        }
    }
}

/// Render one model turn into the task prompt shared by all entry points.
pub fn prompt_for(scope: Scope, asker: &str, text: &str, transcript: &[Line]) -> String {
    crate::prompts::task::llm_prompt_for(scope, asker, text, transcript)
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

#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum CronConclusion {
    Checked {
        reason: String,
        evidence: String,
        next_step: Option<String>,
    },
    NoChange {
        reason: String,
        evidence: String,
        next_step: Option<String>,
    },
    Progress {
        reason: String,
        evidence: String,
        next_step: String,
        task_id: Option<String>,
        note: Option<String>,
    },
    Blocked {
        reason: String,
        evidence: String,
        next_step: String,
    },
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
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

pub(crate) async fn extract_cron_conclusion(
    session: &SessionCompletion,
    run: &crate::integrations::cron::CronRun,
    text: String,
) -> Result<CronConclusion, String> {
    let instructions = crate::prompts::cron::CONCLUSION_PROMPT;
    let trigger = if run.trigger == crate::integrations::cron::Trigger::Dry {
        "dry"
    } else {
        "schedule"
    };
    let mut prompt = format!(
        "定时运行触发器：{trigger}。\n请只从下面完整的本轮终稿抽取结论，不要代为执行或补造事实：\n\n{}",
        text.trim()
    );
    if prompt.len() > 16_000 {
        prompt = crate::clip_head(&prompt, 16_000);
    }
    session.extract_typed(instructions, prompt, &[], 1).await
}

pub(crate) async fn resolve_room_mention(
    session: SessionCompletion,
    prompt: String,
    images: &[Image],
    tools: &super::rig_rmcp::MentionTools,
    table_max_bytes: usize,
) -> Result<RoomMentionRoute, String> {
    let system = crate::prompts::system::room_mention_prompt();
    let decision: RoomMentionDecision = session
        .extract_typed(&system, prompt, images, 1)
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

pub(crate) struct SessionCompletion {
    config: model_gateway::ChatConfig,
    timeout: Duration,
    gateway: super::rig_loop::OneShotGateway,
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
        // One-shot session calls always go through the Rig-native runtime now;
        // `enable_rig_loop` only governs the legacy agent-turn fallback.
        let timeout = model_gateway::gateway_timeout(&config)
            .map_err(|reason| format!("LLM 配置无效：{reason}"))?;
        let gateway = super::rig_loop::OneShotGateway::load(Some(data), &config)?;
        Ok(Some(Self {
            config,
            timeout,
            gateway,
        }))
    }

    fn message(prompt: String, images: &[Image]) -> rig_core::message::Message {
        use rig_core::message::{ImageMediaType, Message, UserContent};
        let mut content = Vec::with_capacity(images.len() + 1);
        content.push(UserContent::text(prompt));
        content.extend(images.iter().map(|image| {
            UserContent::image_base64(&image.data, Some(ImageMediaType::PNG), None)
        }));
        Message::User { content }
    }

    /// Typed one-shot decision through Rig's extractor. A missing/invalid
    /// submission consumes the single retry budget; raw model output is never
    /// echoed in the error.
    pub(crate) async fn extract_typed<T>(
        &self,
        instructions: &str,
        prompt: String,
        images: &[Image],
        retries: usize,
    ) -> Result<T, String>
    where
        T: schemars::JsonSchema
            + serde::de::DeserializeOwned
            + rig_core::wasm_compat::WasmCompatSend
            + rig_core::wasm_compat::WasmCompatSync
            + 'static,
    {
        use rig_agent::completion::StructuredOutputError;
        let message = Self::message(prompt, images);
        let result = tokio::time::timeout(
            self.timeout,
            self.gateway
                .extract_typed(&self.config, instructions, message, retries),
        )
        .await
        .map_err(|_| "会话模型请求超时".to_string())?;
        result.map_err(|error| match error {
            StructuredOutputError::Prompt(_) => "会话模型请求失败".to_string(),
            StructuredOutputError::Deserialization { .. } | StructuredOutputError::EmptyResponse => {
                "会话模型两次未返回可解析的决定（结构化提交不符合协议）；未执行".to_string()
            }
        })
    }
}

async fn gateway_entry(
    mut opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
    session: Option<&str>,
    side: bool,
) -> Result<String, String> {
    if side {
        opts.allow_tools = false;
    }
    if session.is_none() && *cancel.borrow() {
        return Err(STOPPED.into());
    }
    let Some(config) = model_gateway::config_from(crate::data_dir().unwrap_or_else(|| Path::new("")))? else {
        return Err("Rumi agent 未配置模型网关：请在 llm.json 配置 OpenAI 兼容网关".into());
    };
    if session.is_some() {
        return Err("旧 headless 会话不能切到模型网关续接；未新建会话".into());
    }
    let _ = tx.send(Ev::Status("正在接通中".into())).await;
    let mut cancel = cancel;
    run_gateway_turn(&opts, &tx, &mut cancel, config, None).await
}

pub async fn run(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    gateway_entry(opts, tx, cancel, None, false).await
}

pub(crate) async fn resume(
    _voice: &str,
    session: &str,
    _opts: Opts,
    _tx: mpsc::Sender<Ev>,
    _cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    if session.trim().is_empty() {
        return Err("LLM 原会话 ID 为空；未新建会话".into());
    }
    Err("旧 headless 会话已停用；请改用模型网关重新开始".into())
}

pub async fn run_side(
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    gateway_entry(opts, tx, cancel, None, true).await
}

pub async fn run_voice(
    _voice: &str,
    opts: Opts,
    tx: mpsc::Sender<Ev>,
    cancel: watch::Receiver<bool>,
) -> Result<String, String> {
    gateway_entry(opts, tx, cancel, None, false).await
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
    // Legacy direct mode stays tool-less, but no longer owns an HTTP transport:
    // it is a single Rig completion through the same runtime crate as every other
    // one-shot call. Normal agent turns use the Rig loop above.
    let _ = tx.send(Ev::Status("正在请求模型".into())).await;
    let result = async {
        let gateway = super::rig_loop::OneShotGateway::load(crate::data_dir(), &config)?;
        let system = crate::prompts::system::system_prompt(&config, opts);
        let raw = gateway
            .complete_summary(&config, &system, rig_core::message::Message::user(opts.prompt.clone()))
            .await?;
        let answer = normalize_reply(&raw);
        if answer.trim().is_empty() {
            Err("LLM 网关返回空回复".to_string())
        } else {
            Ok(answer)
        }
    }
    .await;
    record_gateway_outcome(opts, &result, started, Some("rig-direct"), Some(log_cap));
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

fn rec_section_safe(rec: &crate::agent::archive::Rec, name: &str, body: &str) {
    rec.section(name, &gateway_log(body));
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

/// Compatibility label only: the active backend is always the in-process Rig gateway.
pub fn which_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("RUMI_LLM_BIN").unwrap_or_else(|| "llm".into()))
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
