//! 首次配置引导：缺什么就说清楚怎么补，不让用户只看到一句底层报错。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::config::{config_path, hub_token, key_path};

const QUICKSTART_URL: &str =
    "https://github.com/picoo-studio/rumi/blob/main/docs/GETTING-STARTED.md#二快速开始";
const LLM_GUIDE_URL: &str =
    "https://github.com/picoo-studio/rumi/blob/main/docs/GETTING-STARTED.md#34-rumi-agent-回合后端";

/// 本机常见 OpenAI 兼容网关端口（顺序决定自动选择的优先级）。
const COMMON_GATEWAY_PORTS: &[(u16, &str)] = &[
    (3425, "magpie"),
    (11434, "Ollama"),
    (1234, "LM Studio"),
    (4000, "LiteLLM"),
    (8000, "OpenAI 兼容"),
    (8080, "OpenAI 兼容"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetectedGateway {
    pub(crate) label: &'static str,
    pub(crate) chat_url: String,
    pub(crate) models: Vec<String>,
}

impl DetectedGateway {
    pub(crate) fn default_model(&self) -> Option<&str> {
        self.models.first().map(String::as_str)
    }

    pub(crate) fn summary(&self) -> String {
        let sample: Vec<&str> = self.models.iter().take(3).map(String::as_str).collect();
        let more = if self.models.len() > sample.len() {
            format!(" 等 {} 个模型", self.models.len())
        } else {
            String::new()
        };
        format!(
            "{}（{}：{}{}）",
            self.chat_url,
            self.label,
            sample.join("、"),
            more
        )
    }
}

/// 探测本机常用端口上的 OpenAI 兼容网关（GET /v1/models 能返回模型列表才算）。
pub(crate) fn detect_gateways() -> Vec<DetectedGateway> {
    COMMON_GATEWAY_PORTS
        .iter()
        .filter_map(|(port, label)| {
            let models = probe_gateway(*port)?;
            Some(DetectedGateway {
                label,
                chat_url: format!("http://127.0.0.1:{port}/v1/chat/completions"),
                models,
            })
        })
        .collect()
}

fn probe_gateway(port: u16) -> Option<Vec<String>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    let request = format!(
        "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 1024 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let body = http_body(&raw)?;
    parse_model_ids(&body)
}

fn http_body(raw: &[u8]) -> Option<Vec<u8>> {
    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
    if !headers.starts_with("http/1.1 200") && !headers.starts_with("http/1.0 200") {
        return None;
    }
    let body = &raw[header_end + 4..];
    if headers.contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else {
        Some(body.to_vec())
    }
}

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&body[..line_end])
            .ok()?
            .split(';')
            .next()?
            .trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            break;
        }
        if body.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
    Some(out)
}

fn parse_model_ids(body: &[u8]) -> Option<Vec<String>> {
    let doc: serde_json::Value = serde_json::from_slice(body).ok()?;
    let data = doc.get("data")?.as_array()?;
    let ids: Vec<String> = data
        .iter()
        .filter_map(|item| item.get("id")?.as_str().map(str::to_string))
        .filter(|id| !id.is_empty())
        .collect();
    (!ids.is_empty()).then_some(ids)
}

static PENDING_NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INIT_CHANGED: AtomicBool = AtomicBool::new(false);

/// TUI 启动前的自动配置：缺配置就补齐，能探测到本机网关就写入模型后端。
/// 返回的说明留存到 TUI 启动后以系统消息展示；实际写入过文件时标记需要自动重载。
pub(crate) fn auto_setup(data: &Path) -> Vec<String> {
    let mut changed = false;
    let mut notes = match crate::cli::config::ensure_base_setup(data) {
        Ok(notes) => {
            if !notes.is_empty() {
                changed = true;
            }
            notes
        }
        Err(error) => vec![format!("自动初始化配置失败：{error}")],
    };
    if !llm_configured(data) {
        match crate::cli::config::auto_configure_llm(data) {
            Ok(Some(mut gateway_notes)) => {
                changed = true;
                notes.append(&mut gateway_notes);
            }
            Ok(None) => notes.push("未检测到本机模型网关，进入引导选择模型后端。".into()),
            Err(error) => notes.push(format!("自动配置模型后端失败：{error}")),
        }
    }
    match crate::cli::config::auto_import_mcp(data) {
        Ok(Some(mut mcp_notes)) => {
            changed = true;
            notes.append(&mut mcp_notes);
        }
        Ok(None) => {}
        Err(error) => notes.push(format!("自动导入 MCP 失败：{error}")),
    }
    if !notes.is_empty() {
        if let Ok(mut pending) = PENDING_NOTES.lock() {
            pending.extend(notes.clone());
        }
    }
    if changed {
        INIT_CHANGED.store(true, Ordering::SeqCst);
    }
    notes
}

pub(crate) fn drain_pending_notes() -> Vec<String> {
    PENDING_NOTES
        .lock()
        .map(|mut notes| std::mem::take(&mut *notes))
        .unwrap_or_default()
}

pub(crate) fn take_init_changed() -> bool {
    INIT_CHANGED.swap(false, Ordering::SeqCst)
}

/// 停在 token 不对时，若本机端口上是同一数据目录的旧 rumi serve，停掉它让新 hub 用当前口令起来。
pub(crate) fn stop_stale_local_hub(data: &Path, port: u16) -> Option<String> {
    #[cfg(unix)]
    {
        let output = std::process::Command::new("lsof")
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
            .output()
            .ok()?;
        let data_text = data.to_string_lossy();
        for pid in String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
        {
            if pid == std::process::id() as i32 {
                continue;
            }
            let Some(command) = process_command(pid) else {
                continue;
            };
            if !command_matches_rumi_hub(&command, &data_text) {
                continue;
            }
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // SAFETY: pid 来自 lsof 且命令行已确认是 rumi hub，只发 SIGTERM（15）。
            if unsafe { kill(pid, 15) } != 0 {
                continue;
            }
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                if TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_err() {
                    break;
                }
            }
            return Some(pid.to_string());
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = (data, port);
        None
    }
}

#[cfg(unix)]
fn process_command(pid: i32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    let command = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!command.is_empty()).then_some(command)
}

fn command_matches_rumi_hub(command: &str, data_text: &str) -> bool {
    if !command.contains("rumi") || !command.contains(" serve") {
        return false;
    }
    command.contains(&format!("--data {data_text}"))
        || command.contains(&format!("--data={data_text}"))
        || (data_text.ends_with("/.rumi") && !command.contains("--data"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetupPrompt {
    ChooseBackend,
    GatewayUrl,
    GatewayModel { url: String },
    GatewayKey { url: String, model: String },
    HeadlessBin,
}

#[derive(Debug, Clone)]
pub(crate) struct SetupWizard {
    pub(crate) prompt: SetupPrompt,
}

pub(crate) enum WizardReply {
    Next,
    Done(Vec<String>),
}

impl SetupWizard {
    pub(crate) fn new() -> Self {
        Self {
            prompt: SetupPrompt::ChooseBackend,
        }
    }

    pub(crate) fn question(&self) -> String {
        match &self.prompt {
            SetupPrompt::ChooseBackend => "未检测到本机模型网关，请在输入框选择模型后端并回车：\n1) OpenAI 兼容网关（填 URL、模型名、密钥）\n2) 本机 headless CLI（如 copilot）".into(),
            SetupPrompt::GatewayUrl => "输入网关 URL（例如 http://127.0.0.1:3425/v1/chat/completions）：".into(),
            SetupPrompt::GatewayModel { url } => format!("输入模型名（网关 {url}）："),
            SetupPrompt::GatewayKey { .. } => "输入 API 密钥（本机网关可直接回车跳过）：".into(),
            SetupPrompt::HeadlessBin => "输入 headless 命令（只填程序名或路径，须支持 --headless --stdio，例如 copilot）：".into(),
        }
    }

    pub(crate) fn accept(&mut self, data: &Path, answer: &str) -> Result<WizardReply, String> {
        let answer = answer.trim();
        match self.prompt.clone() {
            SetupPrompt::ChooseBackend => match answer {
                "1" => {
                    self.prompt = SetupPrompt::GatewayUrl;
                    Ok(WizardReply::Next)
                }
                "2" => {
                    self.prompt = SetupPrompt::HeadlessBin;
                    Ok(WizardReply::Next)
                }
                other => Err(format!("请输入 1 或 2（收到 {other:?}）")),
            },
            SetupPrompt::GatewayUrl => {
                if answer.is_empty() {
                    return Err("网关 URL 不能为空".into());
                }
                if !(answer.starts_with("http://") || answer.starts_with("https://")) {
                    return Err("网关 URL 需以 http:// 或 https:// 开头".into());
                }
                self.prompt = SetupPrompt::GatewayModel {
                    url: answer.to_string(),
                };
                Ok(WizardReply::Next)
            }
            SetupPrompt::GatewayModel { url } => {
                if answer.is_empty() {
                    return Err("模型名不能为空".into());
                }
                self.prompt = SetupPrompt::GatewayKey {
                    url,
                    model: answer.to_string(),
                };
                Ok(WizardReply::Next)
            }
            SetupPrompt::GatewayKey { url, model } => {
                let key = (!answer.is_empty()).then_some(answer);
                let notes = crate::cli::config::set_gateway(data, &url, &model, key)?;
                Ok(WizardReply::Done(notes))
            }
            SetupPrompt::HeadlessBin => {
                let bin = if answer.is_empty() {
                    if command_in_path("copilot") {
                        "copilot"
                    } else {
                        return Err("headless 命令不能为空".into());
                    }
                } else {
                    answer
                };
                let notes = crate::cli::config::set_headless_bin(data, bin)?;
                Ok(WizardReply::Done(notes))
            }
        }
    }
}

pub(crate) fn setup_wizard(data: &Path) -> Option<SetupWizard> {
    if llm_configured(data) {
        None
    } else {
        Some(SetupWizard::new())
    }
}

fn command_in_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .any(|dir| crate::process_util::is_executable_file(&dir.join(name)))
    })
}

/// 当前数据目录还缺哪些首次配置；配置齐了返回 None。
pub(crate) fn setup_guide(data: &Path) -> Option<String> {
    let mut steps: Vec<String> = Vec::new();
    if let Some(warning) = direct_gateway_warning(data) {
        steps.push(warning);
    }
    if !config_path(data).exists() || hub_token(data).is_none() {
        steps.push(
            "生成本机配置与 hub 口令：运行 `rumi config init`（写出 rumi.config.json 和 rumi.key）"
                .into(),
        );
    }
    if !llm_configured(data) {
        let detected = detect_gateways();
        if let Some(gateway) = detected.first() {
            steps.push(format!(
                "配置模型后端：检测到本机网关 {}；运行 `rumi config llm --detect` 自动写入（或 `rumi config llm` 手动选择），详见 [LLM 配置说明]({LLM_GUIDE_URL})",
                gateway.summary()
            ));
        } else {
            steps.push(format!(
                "配置模型后端：运行 `rumi config llm` 按引导选择（OpenAI 兼容网关，或本机 headless CLI 如 copilot），详见 [LLM 配置说明]({LLM_GUIDE_URL})。当前默认调用 `{} --headless --stdio`，普通 `llm` CLI 如 datasette llm 不支持",
                crate::agent::llm::which_bin().display()
            ));
        }
    }
    if steps.is_empty() {
        return None;
    }
    let mut lines = vec![format!(
        "首次使用提示（详见 [快速开始]({QUICKSTART_URL})）："
    )];
    for (index, step) in steps.iter().enumerate() {
        lines.push(format!("{}. {step}", index + 1));
    }
    Some(lines.join("\n"))
}

fn llm_configured(data: &Path) -> bool {
    data.join("llm.json").exists()
        || std::env::var_os("RUMI_LLM_BIN").is_some()
        || crate::config::llm_bin(data).is_some()
}

fn direct_gateway_warning(data: &Path) -> Option<String> {
    let bytes = std::fs::read(data.join("llm.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if doc
        .get("enable_rig_loop")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    Some(
        "模型网关当前是直连模式（未开启 Rig 循环），不会调用工具，可能把工具调用当文本输出；在 llm.json 加 \"enable_rig_loop\": true 并重启 rumi（或运行 `rumi config llm --detect` 重新生成）"
            .into(),
    )
}

/// 连接被 hub 拒绝时，把「token 不对」补成可执行的排查步骤。
pub(crate) fn explain_connect_error(data: &Path, error: &str, loopback: bool) -> Option<String> {
    if !error.contains("token 不对") {
        return None;
    }
    let has_token = hub_token(data).is_some();
    let local_meta = crate::cli::read_hub_meta(data).is_some();
    let mut lines = vec![format!("连接失败：{error}")];
    if loopback && !local_meta && !has_token {
        lines.push(format!(
            "本机端口上的 hub 可能是清理 {} 之前启动的旧进程，它的口令文件已经删了。",
            data.display()
        ));
        lines.push(
            "1. 停掉旧 hub：`rumi service uninstall hub`（装了守护时），或 `pkill -f 'rumi serve'`"
                .into(),
        );
        lines.push("2. 生成配置与口令：`rumi config init`".into());
        lines.push("3. 重新运行 `rumi`".into());
    } else if !has_token {
        lines.push("1. 生成配置与口令：`rumi config init`".into());
        lines.push(
            "2. 如果本机有旧 hub 在运行，先停掉：`rumi service uninstall hub` 或 `pkill -f 'rumi serve'`"
                .into(),
        );
    } else {
        lines.push(format!(
            "核对 {} 里的 hub_token 与 hub 启动口令是否一致（也可用 `--token` 指定）。",
            key_path(data).display()
        ));
        lines.push(
            "如果本机有清理前启动的旧 hub，先停掉：`rumi service uninstall hub` 或 `pkill -f 'rumi serve'`。"
                .into(),
        );
    }
    Some(lines.join("\n"))
}

/// llm 子进程 stderr 显示不支持 `--headless` 时，给出后端配置指引。
pub(crate) fn llm_protocol_hint(stderr: &str) -> Option<String> {
    let lower = stderr.to_ascii_lowercase();
    let unsupported = lower.contains("--headless")
        && (lower.contains("no such option")
            || lower.contains("unknown option")
            || lower.contains("unrecognized")
            || lower.contains("invalid option")
            || lower.contains("usage: llm prompt"));
    if !unsupported {
        return None;
    }
    let last = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(stderr)
        .trim();
    Some(format!(
        "模型后端不兼容：当前 `llm` 命令不支持 rumi 需要的 `--headless --stdio`（例如装的是普通 datasette llm）。\n运行 `rumi config llm` 按引导配置模型后端（OpenAI 兼容网关，或本机 headless CLI 如 copilot），或看 [LLM 配置说明]({LLM_GUIDE_URL})。\n原始错误：{last}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-onboarding-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fresh_dir_guides_config_and_backend() {
        let dir = temp_dir("fresh");
        let guide = setup_guide(&dir).expect("fresh dir needs guide");
        assert!(guide.contains("rumi config init"));
        assert!(guide.contains("rumi config llm"));
        assert!(guide.contains("GETTING-STARTED.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configured_dir_needs_no_guide() {
        let dir = temp_dir("configured");
        std::fs::write(config_path(&dir), r#"{"permissions":{"allow":[]}}"#).unwrap();
        std::fs::write(key_path(&dir), r#"{"hub_token":"t"}"#).unwrap();
        std::fs::write(
            dir.join("llm.json"),
            r#"{"enable_rig_loop":true,"url":"http://127.0.0.1:1/v1/chat/completions","model":"m"}"#,
        )
        .unwrap();
        assert!(setup_guide(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_error_without_local_meta_points_to_stale_hub() {
        let dir = temp_dir("token");
        let hint = explain_connect_error(&dir, "token 不对", true).expect("token error has hint");
        assert!(hint.contains("旧 hub"));
        assert!(hint.contains("rumi config init"));
        assert!(hint.contains("pkill -f 'rumi serve'"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_errors_pass_through() {
        let dir = temp_dir("other");
        assert!(explain_connect_error(&dir, "连接超时", true).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_gateway_reads_chunked_model_list() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let body = r#"{"data":[{"id":"group/never-stuck"},{"id":"model-b"}]}"#;
            let chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", body.len(), body);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{chunk}"
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let models = probe_gateway(port).expect("应识别为 OpenAI 兼容网关");
        handle.join().unwrap();
        assert_eq!(models, vec!["group/never-stuck", "model-b"]);
        assert!(parse_model_ids(br#"{"object":"list"}"#).is_none());
    }

    #[test]
    fn stale_hub_command_matching() {
        assert!(command_matches_rumi_hub(
            "/usr/local/bin/rumi serve --port 8787 --data /tmp/x/.rumi --token-file /tmp/x/.rumi/hub.token",
            "/tmp/x/.rumi"
        ));
        assert!(command_matches_rumi_hub(
            "rumi serve --port 8787",
            "/Users/me/.rumi"
        ));
        assert!(!command_matches_rumi_hub(
            "rumi serve --data /tmp/other",
            "/tmp/x/.rumi"
        ));
        assert!(!command_matches_rumi_hub(
            "python3 -m http.server 8787",
            "/tmp/x/.rumi"
        ));
    }

    #[test]
    fn wizard_configures_gateway_step_by_step() {
        let dir = temp_dir("wizard-gw");
        let mut wizard = SetupWizard::new();
        assert!(matches!(
            wizard.accept(&dir, "1").unwrap(),
            WizardReply::Next
        ));
        assert!(matches!(
            wizard
                .accept(&dir, "http://127.0.0.1:9999/v1/chat/completions")
                .unwrap(),
            WizardReply::Next
        ));
        assert!(matches!(
            wizard.accept(&dir, "model-x").unwrap(),
            WizardReply::Next
        ));
        assert!(matches!(
            wizard.accept(&dir, "sk-test").unwrap(),
            WizardReply::Done(_)
        ));
        let llm: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("llm.json")).unwrap()).unwrap();
        assert_eq!(llm["model"], "model-x");
        assert!(setup_wizard(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wizard_configures_headless_bin() {
        let dir = temp_dir("wizard-bin");
        let mut wizard = SetupWizard::new();
        assert!(matches!(
            wizard.accept(&dir, "2").unwrap(),
            WizardReply::Next
        ));
        assert!(matches!(
            wizard.accept(&dir, "copilot").unwrap(),
            WizardReply::Done(_)
        ));
        assert_eq!(crate::config::llm_bin(&dir).as_deref(), Some("copilot"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn datasette_llm_error_maps_to_guidance() {
        let stderr = "Usage: llm prompt [OPTIONS] [PROMPT]\nTry 'llm prompt --help' for help.\n\nError: No such option '--headless'. Did you mean '--help'?";
        let hint = llm_protocol_hint(stderr).expect("datasette error recognised");
        assert!(hint.contains("rumi config llm"));
        assert!(hint.contains("GETTING-STARTED.md"));
        assert!(hint.contains("](https://"));
        assert!(
            !hint.contains("Usage: llm prompt"),
            "不要把整段 usage 糊给用户"
        );
        assert!(hint.contains("No such option '--headless'"));
        assert!(llm_protocol_hint("connection reset").is_none());
    }
}
