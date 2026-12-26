//! Generic external-agent driver bridge.
//!
//! Driver-specific CLIs emit NDJSON; this module projects each line into Rumi's
//! existing `Prog` / `TaskEvent` transport. It deliberately owns no task state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use rumi_core::protocol::{AgentDriverSpec, ClientMsg, Phase};

use super::execution::{job_task_id, prog, JobReq};

const DSH_BIN_ENV: &str = "RUMI_DSH_BIN";
const DRIVER_DIR: &str = "log/agent-driver";
const MAX_STDERR: usize = 16 * 1024;

/// 交给外部 Agent 的交付回执契约。只描述 Rumi 已有证据门禁认识的格式；
/// 不在这里推断或补造测试数、提交或结论。
const RECEIPT_CONTRACT: &str = r#"交付时给出实际做了什么、验证命令与退出码、改动文件、未完成或受阻项。按实际结果在本轮最后另起输出（不要编造未执行过的测试或提交）：
- 有改动并验证：
RUMI_SELFCHECK {"tests_passed":实测通过数,"baseline_passed":实测基线通过数,"diff_note":"改后与基线差异","artifacts":["交付物相对路径"],"commit":"交付commit，可留空","command":"可复跑的验证命令"}
- 有实际提交时另起一行：RUMI_COMMIT {"sha":"实际提交哈希","files":["实际改动的仓库相对路径"],"message":"实际提交说明"}
- 无新改动、仅分析：RUMI_SELFCHECK {"no_change":{"reason":"具体理由","evidence":"依据"}}
- 受阻：RUMI_SELFCHECK {"blocked":{"reason":"受阻原因","evidence":"依据"}}
- 最后一律另起一行：RUMI_CONCLUSION {"text":"一两句说清结果和下一步，不写内部机制词"}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DriverEvent {
    Session { id: String },
    Progress { phase: Phase, text: String },
    ToolStart { id: String, name: String, target: String },
    ToolEnd {
        id: String,
        name: String,
        target: String,
        success: bool,
        elapsed_ms: Option<u64>,
        error: Option<String>,
    },
    Final { text: String, completed: bool },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DriverState {
    pub(crate) driver: String,
    pub(crate) session_id: String,
    pub(crate) cwd: String,
    pub(crate) updated_ms: u64,
}

fn state_dir(data: &Path) -> PathBuf {
    data.join(DRIVER_DIR)
}

fn state_path(data: &Path, task_id: &str) -> PathBuf {
    state_dir(data).join(format!("{task_id}.json"))
}

fn save_state(data: &Path, task_id: &str, state: &DriverState) -> Result<(), String> {
    std::fs::create_dir_all(state_dir(data))
        .map_err(|error| format!("创建 Agent 驱动状态目录失败：{error}"))?;
    let path = state_path(data, task_id);
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec(state).map_err(|e| e.to_string())?)
        .map_err(|error| format!("写入 Agent 驱动状态失败：{error}"))?;
    std::fs::rename(temp, path).map_err(|error| format!("原子替换 Agent 驱动状态失败：{error}"))
}

pub(crate) fn load_state(data: &Path, task_id: &str) -> Option<DriverState> {
    let bytes = std::fs::read(state_path(data, task_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn safe_target(tool: &str, target: &str) -> String {
    let target = if target.trim().is_empty() {
        tool.to_string()
    } else {
        target.trim().to_string()
    };
    crate::clip_head(
        &target
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" · "),
        96,
    )
}

fn safe_action(driver: &str, tool: &str) -> String {
    let cleaned: String = tool
        .trim()
        .chars()
        .filter(|ch| {
            ch.is_ascii_alphanumeric()
                || ch.is_ascii_punctuation()
                || ('\u{4e00}'..='\u{9fff}').contains(ch)
                || *ch == ' '
        })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return driver.to_string();
    }
    crate::clip_head(cleaned, 48)
}

fn event_result(success: bool, elapsed_ms: Option<u64>) -> String {
    let base = if success { "完成" } else { "失败" };
    elapsed_ms.map_or_else(|| base.to_string(), |ms| format!("{base}（{ms}ms）"))
}

fn tool_target_from_args(tool: &str, args: &Value) -> String {
    if let Some(command) = args.get("command").or_else(|| args.get("cmd")).and_then(Value::as_str) {
        return command.lines().next().unwrap_or(command).to_string();
    }
    if let Some(path) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("filename"))
        .and_then(Value::as_str)
    {
        return path.to_string();
    }
    if args.is_object() && !args.as_object().is_some_and(serde_json::Map::is_empty) {
        return serde_json::to_string(args).unwrap_or_else(|_| tool.to_string());
    }
    tool.to_string()
}

#[derive(Debug, Clone, Deserialize)]
struct DshToolCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    input: Value,
}

impl DshToolCall {
    fn name(&self) -> &str {
        if !self.name.trim().is_empty() {
            &self.name
        } else {
            &self.tool
        }
    }
    fn args(&self) -> &Value {
        if !self.arguments.is_null() {
            &self.arguments
        } else if !self.input.is_null() {
            &self.input
        } else {
            &self.args
        }
    }
}

fn string_field(value: &Value, names: &[&str]) -> String {
    names
        .iter()
        .find_map(|name| value.get(*name).and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

fn dsh_reason_completed(value: &Value) -> bool {
    value
        .get("reason")
        .and_then(|v| v.get("kind"))
        .and_then(Value::as_str)
        == Some("completed")
}

fn dsh_reason_error(value: &Value) -> Option<String> {
    let reason = value.get("reason").or_else(|| value.get("error"))?;
    if reason.as_str().is_some() {
        return reason.as_str().map(str::to_string);
    }
    let code = reason.get("code").or_else(|| reason.get("error").and_then(|e| e.get("code"))).and_then(Value::as_str);
    let message = reason
        .get("message")
        .or_else(|| reason.get("error").and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .unwrap_or("外部 Agent 运行失败");
    Some(if let Some(code) = code {
        format!("{code}: {message}")
    } else {
        message.to_string()
    })
}

/// Parse one DSH `--json` line into Rumi-neutral driver events.
pub(super) fn parse_dsh_line(line: &str) -> Result<Option<Vec<DriverEvent>>, String> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| format!("DSH 事件不是有效 JSON：{error}"))?;
    let ty = value.get("type").and_then(Value::as_str).unwrap_or_default();
    Ok(match ty {
        "session" => {
            let id = string_field(&value, &["sessionId", "session_id", "id"]);
            (!id.is_empty()).then(|| vec![DriverEvent::Session { id }])
        }
        "status" => {
            let phase = string_field(&value, &["phase"]);
            let text = match phase.as_str() {
                "turn_start" => "DSH 正在分析任务".to_string(),
                "step_start" => value
                    .get("step")
                    .map(|n| format!("DSH 开始第 {n} 步"))
                    .unwrap_or_else(|| "DSH 开始下一步".into()),
                "step_end" => "DSH 已完成这一步".to_string(),
                "turn_end" if !dsh_reason_completed(&value) => {
                    if let Some(error) = dsh_reason_error(&value) {
                        format!("DSH 中断：{error}")
                    } else {
                        "DSH 中断了这次运行".to_string()
                    }
                }
                "turn_end" => "DSH 已完成本轮".to_string(),
                _ => return Ok(None),
            };
            Some(vec![DriverEvent::Progress {
                phase: Phase::Note,
                text,
            }])
        }
        "text" => {
            let text = string_field(&value, &["text", "content"]);
            (!text.trim().is_empty()).then(|| vec![DriverEvent::Progress {
                phase: Phase::Note,
                text,
            }])
        }
        "tool_call" => {
            let call: DshToolCall = serde_json::from_value(value.get("call").cloned().unwrap_or(value.clone()))
                .unwrap_or(DshToolCall {
                    id: string_field(&value, &["id", "callId", "call_id"]),
                    name: string_field(&value, &["name", "tool"]),
                    tool: String::new(),
                    arguments: value.get("arguments").cloned().unwrap_or(Value::Null),
                    args: value.get("args").cloned().unwrap_or(Value::Null),
                    input: value.get("input").cloned().unwrap_or(Value::Null),
                });
            let name = call.name().to_string();
            let id = if call.id.trim().is_empty() {
                string_field(&value, &["callId", "call_id"])
            } else {
                call.id.clone()
            };
            let target = tool_target_from_args(&name, call.args());
            (!name.trim().is_empty()).then(|| vec![DriverEvent::ToolStart {
                id,
                name,
                target,
            }])
        }
        "tool_result" => {
            let call_id = string_field(&value, &["callId", "call_id", "id"]);
            let name = string_field(&value, &["name", "tool"]);
            let error = value
                .get("error")
                .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string)
                    .or_else(|| v.as_str().map(str::to_string)));
            let status = value.get("status").and_then(Value::as_str);
            let success = error.is_none()
                && status != Some("error")
                && !value.get("success").is_some_and(|v| v == false)
                && !value.get("is_error").is_some_and(|v| v == true);
            let target = string_field(&value, &["target", "summary"]);
            let target = if target.is_empty() && value.get("result").is_some() {
                value.get("result").and_then(Value::as_str).map(str::to_string).unwrap_or_default()
            } else {
                target
            };
            let elapsed_ms = value.get("duration_ms")
                .or_else(|| value.get("elapsed_ms"))
                .and_then(Value::as_u64);
            Some(vec![DriverEvent::ToolEnd {
                id: call_id,
                name,
                target,
                success,
                elapsed_ms,
                error,
            }])
        }
        "final" => Some(vec![DriverEvent::Final {
            text: string_field(&value, &["text"]),
            completed: dsh_reason_completed(&value),
        }]),
        "error" => Some(vec![DriverEvent::Final {
            text: dsh_reason_error(&value).unwrap_or_else(|| string_field(&value, &["message"])),
            completed: false,
        }]),
        _ => None,
    })
}

struct LiveTools {
    started: HashMap<String, (Instant, String, String)>,
}

impl LiveTools {
    fn new() -> Self {
        Self { started: HashMap::new() }
    }

    fn start(&mut self, id: String, name: String, target: String) -> (String, String) {
        self.started.insert(id.clone(), (Instant::now(), name.clone(), target.clone()));
        (name, target)
    }

    fn finish(
        &mut self,
        id: &str,
        name: String,
        target: String,
        elapsed_ms: Option<u64>,
    ) -> (String, String, Option<u64>) {
        if let Some((started, old_name, old_target)) = self.started.remove(id) {
            return (
                if name.trim().is_empty() { old_name } else { name },
                if target.trim().is_empty() { old_target } else { target },
                Some(elapsed_ms.unwrap_or_else(|| started.elapsed().as_millis() as u64)),
            );
        }
        (name, target, elapsed_ms)
    }
}

fn execution_cwd(spec: &AgentDriverSpec, fallback: &Path, state: Option<&DriverState>) -> PathBuf {
    if let Some(cwd) = state.map(|s| s.cwd.as_str()).filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(cwd);
    }
    if !spec.cwd.trim().is_empty() {
        PathBuf::from(spec.cwd.trim())
    } else {
        fallback.to_path_buf()
    }
}

fn dsh_command() -> PathBuf {
    std::env::var_os(DSH_BIN_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("dsh"))
}

fn build_dsh_command(
    spec: &AgentDriverSpec,
    cwd: &Path,
    state: Option<&DriverState>,
    task: &str,
) -> Command {
    let mut command = Command::new(dsh_command());
    command
        .arg("--profile")
        .arg("headless")
        .arg("--json")
        .arg("--permission-mode")
        .arg("workspace-write")
        .arg("--approval-policy")
        .arg("never")
        .current_dir(cwd);
    if let Some(session) = state.map(|s| s.session_id.as_str()).filter(|s| !s.trim().is_empty()) {
        command.arg("--session-id").arg(session);
    }
    if let Some(git_dir) = git_common_dir(cwd) {
        command.arg("--add-dir").arg(git_dir);
    }
    command.arg("-").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let _ = (spec, task);
    command
}

fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .arg("rev-parse")
        .arg("--path-format=absolute")
        .arg("--git-common-dir")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok().map(|s| s.trim().to_string()))
        .flatten()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

async fn collect_stderr<R: AsyncRead + Unpin>(reader: R) -> String {
    let mut reader = BufReader::new(reader);
    let mut out = String::new();
    let _ = reader.read_to_string(&mut out).await;
    crate::clip_ends(&out, MAX_STDERR)
}

async fn write_task_stdin(child: &mut tokio::process::Child, prompt: &str) -> Result<(), String> {
    let mut stdin = child.stdin.take().ok_or("DSH 子进程缺少 stdin")?;
    use tokio::io::AsyncWriteExt;
    stdin.write_all(prompt.as_bytes()).await.map_err(|e| format!("写 DSH 任务输入失败：{e}"))?;
    stdin.shutdown().await.map_err(|e| format!("关闭 DSH stdin 失败：{e}"))?;
    Ok(())
}

pub(super) async fn run(
    job: &JobReq,
    spec: &AgentDriverSpec,
    net: &mpsc::Sender<ClientMsg>,
    mut cancel: watch::Receiver<bool>,
    cwd: PathBuf,
) -> Result<String, String> {
    if spec.name.trim() != "dsh" {
        return Err(format!("未知外部 Agent 驱动：{}", spec.name));
    }
    if *cancel.borrow() {
        return Err(rumi_core::protocol::STOPPED.into());
    }
    let data = crate::data_dir().ok_or("外部 Agent 驱动缺少 Rumi data 目录")?;
    let task_id = job_task_id(job).ok_or("外部 Agent 驱动只支持任务 job")?;
    let prior = load_state(data, &task_id);
    let cwd = execution_cwd(spec, &cwd, prior.as_ref());
    let cwd = cwd.canonicalize().map_err(|e| format!("外部 Agent 工作目录不可用 {cwd:?}：{e}"))?;
    let lead = if prior.is_some() {
        "继续完成这张 Rumi 任务，不要新建另一套任务，也不要新开第二个会话。"
    } else {
        "完成这张 Rumi 任务；你只负责执行和交付，任务状态与验收仍由 Rumi 记录。"
    };
    let context = if let Some(text) = job
        .task_context()
        .and_then(|state| serde_json::to_string_pretty(state).ok())
    {
        format!("\n\nRumi 任务上下文（只读）：\n```json\n{text}\n```")
    } else {
        String::new()
    };
    let prompt = format!(
        "{lead}\n\n工作要求：只在当前工作目录内修改；只做真实执行和交付，任务状态由 Rumi 记录。\n\n{RECEIPT_CONTRACT}\n\n实际任务：\n{}{context}",
        job.driver_task_text()
    );
    let _ = net.send(prog(job, Phase::Thinking, "正在启动 DSH 执行".into())).await;
    let mut command = build_dsh_command(spec, &cwd, prior.as_ref(), &prompt);
    let mut child = command.spawn().map_err(|e| format!("启动 DSH 驱动失败：{e}"))?;
    if let Err(error) = write_task_stdin(&mut child, &prompt).await {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(error);
    }
    let stdout = child.stdout.take().ok_or("DSH 子进程缺少 stdout")?;
    let stderr = child.stderr.take().ok_or("DSH 子进程缺少 stderr")?;
    let stderr_task = tokio::spawn(collect_stderr(stderr));
    let mut lines = BufReader::new(stdout).lines();
    let mut live_tools = LiveTools::new();
    let mut session_id = prior.as_ref().map(|s| s.session_id.clone()).unwrap_or_default();
    let mut final_text = String::new();
    let mut final_completed = false;
    loop {
        tokio::select! {
            changed = cancel.changed() => {
                if changed.is_ok() && *cancel.borrow() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(rumi_core::protocol::STOPPED.into());
                }
            }
            line = lines.next_line() => {
                let Some(line) = line.map_err(|e| format!("读取 DSH stdout 失败：{e}"))? else { break; };
                let events = match parse_dsh_line(&line) {
                    Ok(Some(events)) => events,
                    Ok(None) => continue,
                    Err(error) => {
                        let _ = net.send(prog(job, Phase::Note, error)).await;
                        continue;
                    }
                };
                for event in events {
                    match event {
                        DriverEvent::Session { id } => {
                            session_id = id.clone();
                            let state = DriverState {
                                driver: "dsh".into(),
                                session_id: id.clone(),
                                cwd: cwd.to_string_lossy().into_owned(),
                                updated_ms: rumi_core::protocol::now_ms(),
                            };
                            save_state(data, &task_id, &state)?;
                        }
                        DriverEvent::Progress { phase, text } => {
                            let _ = net.send(prog(job, phase, text)).await;
                        }
                        DriverEvent::ToolStart { id, name, target } => {
                            let (name, target) = live_tools.start(id, name, target);
                            let _ = net.send(prog(job, Phase::Note, format!("DSH 调用 {}：{}", name, safe_target(&name, &target)))).await;
                        }
                        DriverEvent::ToolEnd { id, name, target, success, elapsed_ms, error } => {
                            let (name, target, elapsed_ms) = live_tools.finish(&id, name, target, elapsed_ms);
                            let target = safe_target(&name, &target);
                            let result = event_result(success, elapsed_ms);
                            if let Some(error) = error {
                                let _ = net.send(prog(
                                    job,
                                    Phase::Note,
                                    format!("DSH 工具 {} 失败：{}", name, crate::clip_head(&error, 240)),
                                )).await;
                            }
                            let _ = net.send(ClientMsg::TaskEvent {
                                job_id: job.job_id.clone(),
                                action: safe_action("DSH", &name),
                                target,
                                result,
                            }).await;
                        }
                        DriverEvent::Final { text, completed } => {
                            final_text = text;
                            final_completed = completed;
                        }
                    }
                }
            }
        }
    }
    let status = child.wait().await.map_err(|e| format!("等待 DSH 子进程失败：{e}"))?;
    let stderr = stderr_task.await.unwrap_or_default();
    if !status.success() || !final_completed {
        let detail = if !stderr.trim().is_empty() { stderr } else { final_text.clone() };
        return Err(format!(
            "DSH 执行未完成：{}",
            if detail.trim().is_empty() { "未收到完成回执".into() } else { crate::clip_head(&detail, 2000) }
        ));
    }
    if final_text.trim().is_empty() {
        return Err("DSH 执行完成但没有返回最终交付文本".into());
    }
    if !session_id.is_empty() {
        save_state(data, &task_id, &DriverState {
            driver: "dsh".into(),
            session_id,
            cwd: cwd.to_string_lossy().into_owned(),
            updated_ms: rumi_core::protocol::now_ms(),
        })?;
    }
    Ok(final_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dsh_session_status_final_and_error() {
        let session = parse_dsh_line(r#"{"type":"session","sessionId":"session-1","cwd":"/tmp/repo"}"#).unwrap().unwrap();
        assert!(matches!(&session[0], DriverEvent::Session { id } if id == "session-1"));
        let final_ok = parse_dsh_line(r#"{"type":"final","sessionId":"session-1","reason":{"kind":"completed"},"text":"ok"}"#).unwrap().unwrap();
        assert!(matches!(&final_ok[0], DriverEvent::Final { text, completed: true } if text == "ok"));
        let error = parse_dsh_line(r#"{"type":"error","message":"boom"}"#).unwrap().unwrap();
        assert!(matches!(&error[0], DriverEvent::Final { text, completed: false } if text == "boom"));
    }

    #[test]
    fn maps_dsh_tools_to_safe_rumi_events() {
        let call = parse_dsh_line(r#"{"type":"tool_call","callId":"c1","tool":"bash","input":{"command":"cargo test --locked --lib"}}"#).unwrap().unwrap();
        assert!(matches!(&call[0], DriverEvent::ToolStart { id, name, target } if id == "c1" && name == "bash" && target.contains("cargo test")));
        let result = parse_dsh_line(r#"{"type":"tool_result","callId":"c1","status":"completed","result":"exit 0"}"#).unwrap().unwrap();
        assert!(matches!(&result[0], DriverEvent::ToolEnd { id, success: true, elapsed_ms: None, .. } if id == "c1"));
        assert_eq!(event_result(true, Some(42)), "完成（42ms）");
        assert_eq!(event_result(false, None), "失败");
        assert_eq!(safe_target("bash", "a\n\n b"), "a · b");
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn process_test_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-external-agent-{tag}-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_fake_dsh(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("fake-dsh.sh");
        std::fs::write(&bin, format!("#!/bin/sh\ncat >/dev/null\n{}\n", body)).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        bin
    }

    fn job_with_text(task_id: &str, text: &str) -> JobReq {
        JobReq::from_server(
            serde_json::from_value(serde_json::json!({
                "t":"job","job_id":"driver-job","scope":"room","asker":"mac",
                "text":text,
                "transcript":[{"from":"__rumi_execution_context__","text":serde_json::json!({"id":task_id}).to_string()}],
                "task":true,"edit":true
            }))
            .unwrap(),
            "rumi",
        )
        .unwrap()
    }

    fn job(task_id: &str) -> JobReq {
        job_with_text(task_id, "分析并修改当前仓库；测试后给证据")
    }

    #[tokio::test]
    async fn dsh_process_streams_events_and_requires_completed_final() {
        let _guard = process_test_lock().lock().unwrap();
        let dir = temp("process");
        let workdir = dir.join("repo");
        std::fs::create_dir(&workdir).unwrap();
        let bin = write_fake_dsh(
            &dir,
            r#"printf '%s\n' \
'{"type":"session","sessionId":"session-fake","cwd":"/tmp/repo"}' \
'{"type":"status","phase":"step_start","turn":1,"step":1}' \
'{"type":"tool_call","callId":"c1","tool":"bash","input":{"command":"cargo test"}}' \
'{"type":"tool_result","callId":"c1","status":"completed","result":"ok"}' \
'{"type":"final","sessionId":"session-fake","reason":{"kind":"completed"},"text":"完成并通过测试"}'"#,
        );
        let _env = std::sync::Mutex::new(());
        std::env::set_var(DSH_BIN_ENV, &bin);
        crate::set_data(dir.join("data"));
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let spec = AgentDriverSpec { name: "dsh".into(), cwd: workdir.to_string_lossy().into_owned() };
        let result = run(&job("task-driver-1"), &spec, &tx, cancel_rx, workdir.clone())
            .await
            .expect("driver succeeds");
        assert_eq!(result, "完成并通过测试");
        let state = load_state(crate::data_dir().unwrap(), "task-driver-1").expect("state");
        assert_eq!(state.session_id, "session-fake");
        let mut saw_progress = false;
        let mut saw_tool = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ClientMsg::Prog { phase: Phase::Note, .. } => saw_progress = true,
                ClientMsg::TaskEvent { action, result, .. } if action == "bash" => {
                    saw_tool = result.starts_with("完成");
                }
                ClientMsg::TaskEvent { action, .. } if action == "llm_session" => {
                    panic!("外部驱动会话不能伪装成 Rumi llm_session 链接");
                }
                _ => {}
            }
        }
        assert!(saw_progress, "事件流应投影为任务进度");
        assert!(saw_tool, "DSH tool_result 应落成 Rumi TaskEvent");
        std::env::remove_var(DSH_BIN_ENV);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dsh_non_completed_final_is_an_execution_error() {
        let _guard = process_test_lock().lock().unwrap();
        let dir = temp("error");
        let workdir = dir.join("repo");
        std::fs::create_dir(&workdir).unwrap();
        let bin = write_fake_dsh(
            &dir,
            r#"printf '%s\n' \
'{"type":"session","sessionId":"session-fake-error"}' \
'{"type":"final","sessionId":"session-fake-error","reason":{"kind":"error","error":{"code":"MISSING_CREDENTIAL","message":"没有凭据"}},"text":""}'
exit 1"#,
        );
        std::env::set_var(DSH_BIN_ENV, &bin);
        crate::set_data(dir.join("data"));
        let (tx, _rx) = mpsc::channel(8);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let spec = AgentDriverSpec { name: "dsh".into(), cwd: workdir.to_string_lossy().into_owned() };
        let error = run(&job("task-driver-error"), &spec, &tx, cancel_rx, workdir)
            .await
            .expect_err("exit 1 + error final must fail");
        assert!(error.contains("DSH 执行未完成"), "{error}");
        assert!(!error.contains("完成并通过测试"), "{error}");
        std::env::remove_var(DSH_BIN_ENV);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn server_job_with_agent_driver_uses_external_driver() {
        let _guard = process_test_lock().lock().unwrap();
        let dir = temp("server-job");
        let workdir = dir.join("repo");
        std::fs::create_dir(&workdir).unwrap();
        let bin = write_fake_dsh(
            &dir,
            r#"printf '%s\n' \
'{"type":"session","sessionId":"session-server-job"}' \
'{"type":"tool_call","callId":"c1","tool":"read","input":{"file_path":"probe.txt"}}' \
'{"type":"tool_result","callId":"c1","status":"completed","result":"probe result"}' \
'{"type":"final","sessionId":"session-server-job","reason":{"kind":"completed"},"text":"读到了结果"}'"#,
        );
        std::env::set_var(DSH_BIN_ENV, &bin);
        crate::set_data(dir.join("data"));
        let msg: rumi_core::protocol::ServerMsg = serde_json::from_value(serde_json::json!({
            "t":"job","job_id":"driver-server-job","scope":"room","asker":"mac",
            "text":"读 probe.txt",
            "transcript":[{"from":"__rumi_execution_context__","text":serde_json::json!({"id":"task-server-job"}).to_string()}],
            "edit":true,"rumi":true,"voice":"","prior":"","task":true,
            "agent_driver":{"name":"dsh","cwd":workdir.to_string_lossy()}
        }))
        .unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        crate::client::execution::run_from_server_job(
            msg,
            "rumi",
            String::new(),
            cancel_rx,
            tx,
            true,
        )
        .await;
        let mut done = None;
        let mut tool = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ClientMsg::Prog { phase: Phase::Done, text, .. } => done = Some(text),
                ClientMsg::TaskEvent { action, result, .. } if action == "read" => {
                    tool = result.starts_with("完成");
                }
                _ => {}
            }
        }
        assert_eq!(done.as_deref(), Some("读到了结果"));
        assert!(tool, "run_from_server_job 分流后工具事件也要落在现有通道");
        std::env::remove_var(DSH_BIN_ENV);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn driver_continue_request_runs_external_driver_not_rumi_resume() {
        let _guard = process_test_lock().lock().unwrap();
        let dir = temp("continue");
        let workdir = dir.join("repo");
        std::fs::create_dir(&workdir).unwrap();
        let capture = dir.join("stdin.txt");
        let bin = dir.join("fake-dsh.sh");
        let script = format!(
            "#!/bin/sh\ncat > '{}'\nprintf '%s\\n' '{{\"type\":\"session\",\"sessionId\":\"session-continue\"}}' '{{\"type\":\"final\",\"sessionId\":\"session-continue\",\"reason\":{{\"kind\":\"completed\"}},\"text\":\"续跑完成\"}}'\n",
            capture.display()
        );
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        std::env::set_var(DSH_BIN_ENV, &bin);
        crate::set_data(dir.join("data"));

        let request = crate::task_ops::ContinueRequest {
            task_id: "task-driver-continue".into(),
            kind: "thread".into(),
            session_id: String::new(),
            open: String::new(),
            text: "新的要求：补充边界测试并说明。".into(),
            previous: "上一轮结论".into(),
        };
        let spec = AgentDriverSpec {
            name: "dsh".into(),
            cwd: workdir.to_string_lossy().into_owned(),
        };
        let mut req = JobReq::from_server(
            serde_json::from_value(serde_json::json!({
                "t":"job","job_id":"driver-continue-job","scope":"room","asker":"mac",
                "text":request.encode(),
                "transcript":[
                    {"from":"__rumi_execution_context__","text":serde_json::json!({"id":"task-driver-continue"}).to_string()},
                    {"from":crate::task_ops::CONTINUE_FROM,"text":request.encode()}
                ],
                "task":true,"edit":true,
                "agent_driver":spec
            }))
            .unwrap(),
            "rumi",
        )
        .unwrap();
        req.agent_driver = Some(spec);
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        // Driver must win before run_manual_continue() sees the ContinueRequest.
        crate::client::execution::run_plain(req, tx, workdir.clone(), true, cancel_rx, None).await;
        let mut done = None;
        while let Ok(msg) = rx.try_recv() {
            if let ClientMsg::Prog { phase: Phase::Done, text, .. } = msg {
                done = Some(text);
            }
        }
        assert_eq!(done.as_deref(), Some("续跑完成"));
        let prompt = std::fs::read_to_string(&capture).unwrap();
        assert!(prompt.contains("新的要求：补充边界测试并说明。"), "{prompt}");
        assert!(prompt.contains("上一轮结论"), "{prompt}");
        assert!(!prompt.contains(crate::task_ops::CONTINUE_PREFIX), "线协议不能被当成正文：{prompt}");
        assert_eq!(
            load_state(crate::data_dir().unwrap(), "task-driver-continue").unwrap().session_id,
            "session-continue"
        );
        std::env::remove_var(DSH_BIN_ENV);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires signed-in DSH credentials in the launch environment"]
    async fn real_dsh_driver_streams_tool_and_persists_session() {
        let _guard = process_test_lock().lock().unwrap();
        let dir = temp("real");
        let workdir = dir.join("repo");
        std::fs::create_dir(&workdir).unwrap();
        std::fs::write(workdir.join("probe.txt"), "RUMI_DSH_LIVE_PROBE_7319\n").unwrap();
        crate::set_data(dir.join("data"));
        std::env::remove_var(DSH_BIN_ENV);
        let (tx, mut rx) = mpsc::channel(64);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let spec = AgentDriverSpec {
            name: "dsh".into(),
            cwd: workdir.to_string_lossy().into_owned(),
        };
        let req = job_with_text(
            "task-real-dsh",
            "用工具读取当前目录 probe.txt 的内容，然后只回答文件中的字符串；不要修改任何文件。",
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(180),
            run(&req, &spec, &tx, cancel_rx, workdir.clone()),
        )
        .await
        .expect("real DSH run timed out")
        .expect("real DSH driver failed");
        assert!(result.contains("RUMI_DSH_LIVE_PROBE_7319"), "{result}");
        let state = load_state(crate::data_dir().unwrap(), "task-real-dsh").expect("driver state");
        assert!(state.session_id.starts_with("session-"), "{state:?}");
        let mut saw_tool = false;
        let mut saw_progress = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ClientMsg::Prog { phase: Phase::Note, .. } => saw_progress = true,
                ClientMsg::TaskEvent { action, result, .. }
                    if action.contains("read") && result.starts_with("完成") =>
                {
                    saw_tool = true;
                }
                _ => {}
            }
        }
        assert!(saw_progress, "真实 DSH 事件应进入任务进度");
        assert!(saw_tool, "真实 DSH 工具调用应落成 Rumi 工具事件");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
