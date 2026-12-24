//! 外部通道能力约定与「不可用」闸门。
//!
//! 声明单一来源是 `data/channels/capabilities.json`（编译期内嵌）；健康状态由
//! `scripts/channel-probe.py` 探测后写到 `~/.rumi/channel-health.json`。调用侧先在
//! 本模块判定：通道被标注为 `down` 时，第一次就返回「不可用 + 替代通道」，既不调用
//! 该通道，也不做任何重试。
//!
//! 覆盖四类调用口：
//! - MCP 服务器加载（`rig_rmcp::load`）：不可用通道的服务器整个跳过，不建连接；
//! - 未知工具回执（`unknown_tool::classify_unknown_tool`／Rig invalid-call hook）：点名该通道工具时直返提示；
//! - 执行器派单（`tools::task`）：`assignee` 命中不可用通道时直接报错，不建卡/不改派；
//! - 系统提示词（`rig_loop` preamble）：把不可用通道与替代通道先说给模型。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const CONTRACT_TEXT: &str = include_str!("../../data/channels/capabilities.json");

#[derive(Deserialize)]
struct ContractDoc {
    #[serde(default)]
    health_state_file: String,
    #[serde(default = "default_ttl_secs")]
    health_ttl_secs: u64,
    channels: Vec<Channel>,
}

fn default_ttl_secs() -> u64 {
    1800
}

#[derive(Deserialize)]
pub(crate) struct Channel {
    pub(crate) id: String,
    pub(crate) label: String,
    #[serde(rename = "match", default)]
    pub(crate) matcher: ChannelMatch,
    #[serde(default)]
    pub(crate) fallback: Vec<Fallback>,
}

#[derive(Deserialize, Default)]
pub(crate) struct ChannelMatch {
    #[serde(default)]
    pub(crate) mcp_servers: Vec<String>,
    #[serde(default)]
    pub(crate) tool_prefixes: Vec<String>,
    #[serde(default)]
    pub(crate) bare_tools: Vec<String>,
    #[serde(default)]
    pub(crate) executors: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct Fallback {
    pub(crate) channel: String,
    #[serde(default)]
    pub(crate) how: String,
}

fn contract() -> &'static ContractDoc {
    static DOC: OnceLock<ContractDoc> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(CONTRACT_TEXT).expect("通道能力约定 data/channels/capabilities.json 无法解析")
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 探测入口写下的健康快照；未知字段忽略，坏 JSON 视为空快照（不拦任何通道）。
#[derive(Clone, Debug, Default)]
pub(crate) struct Health {
    entries: BTreeMap<String, Entry>,
    now_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Entry {
    pub(crate) status: String,
    pub(crate) error_class: String,
    pub(crate) reason: String,
    pub(crate) attempts: u32,
    pub(crate) checked_ms: u64,
}

impl Health {
    pub(crate) fn parse(text: &str, now_ms: u64) -> Self {
        let mut entries = BTreeMap::new();
        if let Ok(doc) = serde_json::from_str::<serde_json::Value>(text) {
            if let Some(channels) = doc.get("channels").and_then(|value| value.as_object()) {
                for (id, item) in channels {
                    entries.insert(
                        id.clone(),
                        Entry {
                            status: text_of(item, "status"),
                            error_class: text_of(item, "error_class"),
                            reason: text_of(item, "reason"),
                            attempts: item.get("attempts").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                            checked_ms: item.get("checked_ms").and_then(|v| v.as_u64()).unwrap_or(0),
                        },
                    );
                }
            }
        }
        Self { entries, now_ms }
    }

    pub(crate) fn mark_down(mut self, id: &str, error_class: &str, reason: &str, attempts: u32) -> Self {
        self.entries.insert(
            id.to_string(),
            Entry {
                status: "down".into(),
                error_class: error_class.into(),
                reason: reason.into(),
                attempts,
                checked_ms: self.now_ms,
            },
        );
        self
    }

    fn down(&self, id: &str) -> Option<&Entry> {
        let entry = self.entries.get(id)?;
        if entry.status != "down" {
            return None;
        }
        let ttl_ms = contract().health_ttl_secs.saturating_mul(1000);
        if ttl_ms > 0 && entry.checked_ms > 0 && self.now_ms.saturating_sub(entry.checked_ms) > ttl_ms {
            return None;
        }
        Some(entry)
    }
}

fn text_of(item: &serde_json::Value, key: &str) -> String {
    item.get(key).and_then(|value| value.as_str()).unwrap_or_default().to_string()
}

fn state_path() -> PathBuf {
    let raw = contract().health_state_file.trim().to_string();
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn current_health() -> Health {
    let now = now_ms();
    let path = std::env::var("RUMI_CHANNEL_HEALTH_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state_path());
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut health = Health::parse(&text, now);
    // 手工/任务即时标注：RUMI_CHANNEL_DOWN=dingtalk,chrome-script（逗号分隔），优先于探测快照。
    if let Ok(list) = std::env::var("RUMI_CHANNEL_DOWN") {
        for id in list.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            health = health.mark_down(id, "marked_down", "RUMI_CHANNEL_DOWN 手工标注", 0);
        }
    }
    health
}

fn down_for_tool<'a>(health: &'a Health, name: &str) -> Option<(&'static Channel, &'a Entry)> {
    let channel = channel_for_tool(name)?;
    let entry = health.down(&channel.id)?;
    Some((channel, entry))
}

fn channel_for_tool(name: &str) -> Option<&'static Channel> {
    let channels = &contract().channels;
    if let Some(channel) = channels
        .iter()
        .find(|channel| channel.matcher.tool_prefixes.iter().any(|prefix| name.starts_with(prefix.as_str())))
    {
        return Some(channel);
    }
    if name.starts_with("mcp_") {
        return None;
    }
    channels
        .iter()
        .find(|channel| channel.matcher.bare_tools.iter().any(|tool| tool == name))
}

fn channel_for_mcp_server(server: &str) -> Option<&'static Channel> {
    contract()
        .channels
        .iter()
        .find(|channel| channel.matcher.mcp_servers.iter().any(|item| item == server))
}

fn channel_for_executor(executor: &str) -> Option<&'static Channel> {
    contract()
        .channels
        .iter()
        .find(|channel| channel.matcher.executors.iter().any(|item| item == executor))
}

fn fallback_text(channel: &Channel) -> String {
    if channel.fallback.is_empty() {
        return "（无预置替代通道，停下交回人工）".to_string();
    }
    channel
        .fallback
        .iter()
        .map(|item| {
            if item.how.trim().is_empty() {
                item.channel.clone()
            } else {
                format!("{}（{}）", item.channel, item.how)
            }
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn feedback(channel: &Channel, entry: &Entry) -> String {
    let reason = if entry.reason.trim().is_empty() {
        "健康探测失败"
    } else {
        entry.reason.trim()
    };
    let class = if entry.error_class.trim().is_empty() {
        "unknown"
    } else {
        entry.error_class.trim()
    };
    format!(
        "【系统】通道「{}」（{}）当前不可用：{}（错误类别 {}，探测 {} 次）。第一次调用即直返，不重试本通道、不调用其工具；请立刻改走替代通道：{}。",
        channel.label,
        channel.id,
        reason,
        class,
        entry.attempts.max(1),
        fallback_text(channel)
    )
}

fn log_gate(channel: &Channel, entry: &Entry) {
    let fallbacks = channel
        .fallback
        .iter()
        .map(|item| item.channel.as_str())
        .collect::<Vec<_>>()
        .join("/");
    crate::log_err_here(&format!(
        "通道 {} 标注不可用（{}），调用侧第一次即直返替代通道 [{}]，未调用、未重试",
        channel.id, entry.error_class, fallbacks
    ));
}

/// MCP 服务器加载前的闸门：通道不可用时返回提示（调用方跳过加载，不建连接）。
pub(crate) fn mcp_server_feedback(server: &str) -> Option<String> {
    let health = current_health();
    let (channel, entry) = mcp_gate(&health, server)?;
    log_gate(channel, entry);
    Some(feedback(channel, entry))
}

fn mcp_gate<'a>(health: &'a Health, server: &str) -> Option<(&'static Channel, &'a Entry)> {
    let channel = channel_for_mcp_server(server)?;
    let entry = health.down(&channel.id)?;
    Some((channel, entry))
}

/// 未知工具回执前的闸门：工具名指向不可用通道时第一次就回「不可用 + 替代通道」。
pub(crate) fn tool_feedback(name: &str) -> Option<String> {
    let health = current_health();
    let (channel, entry) = down_for_tool(&health, name)?;
    log_gate(channel, entry);
    Some(feedback(channel, entry))
}

/// 执行器派单闸门：`assignee` 是不可用通道时直接报错，不建卡、不改派。
pub(crate) fn executor_gate(executor: &str) -> Result<(), String> {
    let health = current_health();
    let Some((channel, entry)) = executor_block(&health, executor.trim()) else {
        return Ok(());
    };
    log_gate(channel, entry);
    Err(format!("{}本次派单未提交。", feedback(channel, entry)))
}

fn executor_block<'a>(health: &'a Health, executor: &str) -> Option<(&'static Channel, &'a Entry)> {
    let channel = channel_for_executor(executor)?;
    let entry = health.down(&channel.id)?;
    Some((channel, entry))
}

/// 系统提示词里的通道不可用提示；没有不可用通道时为空串。
pub(crate) fn preamble_block() -> String {
    preamble_block_in(&current_health())
}

fn preamble_block_in(health: &Health) -> String {
    let rows = contract()
        .channels
        .iter()
        .filter_map(|channel| {
            let entry = health.down(&channel.id)?;
            let fallbacks = channel
                .fallback
                .iter()
                .map(|item| item.channel.as_str())
                .collect::<Vec<_>>()
                .join("、");
            Some(format!("{}（{}，探测 {} 次；替代：{}）", channel.id, entry.error_class, entry.attempts.max(1), fallbacks))
        })
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return String::new();
    }
    format!(
        "\n\n【系统】通道不可用（健康探测已标注，其工具已摘除）：{}。不要调用这些通道，也不要重试；直接走替代通道。",
        rows.join("；")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> u64 {
        now_ms()
    }

    fn snapshot(json: &str) -> Health {
        Health::parse(json, now())
    }

    fn snapshot_of(value: serde_json::Value) -> Health {
        Health::parse(&value.to_string(), now())
    }

    #[test]
    fn contract_declares_all_required_channels_with_fallback() {
        let ids = contract().channels.iter().map(|c| c.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["dingtalk", "max-bridge", "browser", "chrome-script"]);
        for channel in &contract().channels {
            assert!(!channel.label.trim().is_empty(), "{} 缺 label", channel.id);
            assert!(!channel.fallback.is_empty(), "{} 缺降级路径", channel.id);
        }
    }

    #[test]
    fn tool_and_executor_names_map_to_declared_channels() {
        assert_eq!(
            channel_for_tool("mcp_chrome_script_active_tab").map(|c| c.id.as_str()),
            Some("chrome-script")
        );
        assert_eq!(channel_for_tool("active_tab").map(|c| c.id.as_str()), Some("chrome-script"));
        assert_eq!(
            channel_for_tool("mcp_max_bridge_list_workspaces").map(|c| c.id.as_str()),
            Some("max-bridge")
        );
        assert!(channel_for_tool("mcp_figma_apply_paint_style").is_none());
        assert_eq!(
            channel_for_mcp_server("chrome-script").map(|c| c.id.as_str()),
            Some("chrome-script")
        );
        assert_eq!(channel_for_executor("dws").map(|c| c.id.as_str()), Some("dingtalk"));
        assert_eq!(channel_for_executor("browser").map(|c| c.id.as_str()), Some("browser"));
        assert!(channel_for_executor("mac").is_none());
    }

    #[test]
    fn chrome_script_timeout_first_call_returns_unavailable_and_fallbacks() {
        let health = snapshot_of(serde_json::json!({"channels": {"chrome-script": {
            "status": "down", "error_class": "timeout", "reason": "外部工具等待超时（180s）",
            "attempts": 2, "checked_ms": now()
        }}}));
        // 第一次调用就拿到「不可用 + 替代通道」，没有第二次尝试。
        let text =
            tool_feedback_in(&health, "mcp_chrome_script_active_tab").expect("第 1 次必须直返不可用");
        assert!(text.contains("不可用"), "{text}");
        assert!(text.contains("timeout"), "{text}");
        assert!(text.contains("不重试"), "{text}");
        assert!(text.contains("browser"), "{text}");
        // 裸工具名（旧卡/旧提示词里的 active_tab）同样第一步就命中。
        assert_eq!(tool_feedback_in(&health, "active_tab").as_deref(), Some(text.as_str()));
        // 同类名字但通道正常的工具不拦。
        let up = snapshot_of(serde_json::json!({"channels": {"chrome-script": {
            "status": "up", "checked_ms": now()
        }}}));
        assert!(tool_feedback_in(&up, "mcp_chrome_script_active_tab").is_none());
        // 不存在的通道不拦。
        assert!(tool_feedback_in(&up, "mcp_unknown_x").is_none());
    }

    #[test]
    fn stale_or_healthy_snapshot_does_not_block() {
        let ttl_ms = contract().health_ttl_secs * 1000;
        let old = now().saturating_sub(ttl_ms + 1000);
        let stale = snapshot_of(serde_json::json!({"channels": {"chrome-script": {
            "status": "down", "error_class": "timeout", "attempts": 2, "checked_ms": old
        }}}));
        assert!(tool_feedback_in(&stale, "mcp_chrome_script_active_tab").is_none());
        let missing = snapshot(r#"{"channels":{}}"#);
        assert!(tool_feedback_in(&missing, "mcp_chrome_script_active_tab").is_none());
        let broken = Health::parse("not json", now());
        assert!(tool_feedback_in(&broken, "mcp_chrome_script_active_tab").is_none());
    }

    #[test]
    fn executor_gate_blocks_down_channel_with_fallback() {
        let health = snapshot_of(serde_json::json!({"channels": {"dingtalk": {
            "status": "down", "error_class": "login_missing", "reason": "keychain_unavailable",
            "attempts": 1, "checked_ms": now()
        }}}));
        let (channel, entry) = executor_block(&health, "dws").expect("dws 不可用必须直返");
        let message = format!("{}本次派单未提交。", feedback(channel, entry));
        assert!(message.contains("不可用"), "{message}");
        assert!(message.contains("browser"), "{message}");
        assert!(message.contains("本次派单未提交"), "{message}");
        assert!(executor_block(&health, "mac").is_none());
    }

    #[test]
    fn mcp_server_gate_and_preamble_list_down_channels() {
        let health = snapshot_of(serde_json::json!({"channels": {
            "dingtalk": {"status": "down", "error_class": "login_missing", "attempts": 1, "checked_ms": now()},
            "chrome-script": {"status": "down", "error_class": "no_readable_tab", "attempts": 1, "checked_ms": now()},
            "max-bridge": {"status": "up", "checked_ms": now()}
        }}));
        let text = mcp_gate(&health, "chrome-script")
            .map(|(c, e)| feedback(c, e))
            .expect("chrome-script 服务器应被拦下");
        assert!(text.contains("browser"), "{text}");
        assert!(mcp_gate(&health, "max-bridge").is_none());
        let preamble = preamble_block_in(&health);
        assert!(preamble.contains("dingtalk"), "{preamble}");
        assert!(preamble.contains("chrome-script"), "{preamble}");
        assert!(preamble.contains("替代"), "{preamble}");
        assert!(!preamble.contains("max-bridge（"), "{preamble}");
        assert!(preamble_block_in(&snapshot(r#"{"channels":{}}"#)).is_empty());
    }

    #[test]
    fn simulated_chrome_script_timeout_probe_drives_first_call_gate() {
        // 验收场景：故意让 chrome-script 超时（不真调）→ 探测入口写状态快照 → 调用侧第 1 次就回「不可用 + 替代通道」。
        let dir = std::env::temp_dir().join(format!("rumi-channel-accept-{}-{}", std::process::id(), now()));
        let _ = std::fs::create_dir_all(&dir);
        let state = dir.join("channel-health.json");
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = std::process::Command::new("python3")
            .arg(repo.join("scripts/channel-probe.py"))
            .args(["--channel", "chrome-script", "--simulate", "chrome-script=timeout", "--retries", "1"])
            .arg("--state")
            .arg(&state)
            .arg("--json")
            .output()
            .expect("需要 python3 跑 scripts/channel-probe.py");
        assert_eq!(output.status.code(), Some(1), "模拟 down 时探测入口应退 1");
        let text = std::fs::read_to_string(&state).expect("探测入口应写出状态快照");
        let health = Health::parse(&text, now());
        let entry = health.entries.get("chrome-script").expect("快照里应有 chrome-script");
        assert_eq!(entry.status, "down");
        assert_eq!(entry.error_class, "timeout");
        assert!(entry.attempts <= 1 + 2, "失败重试不超过 2 次：attempts={}", entry.attempts);
        assert_eq!(entry.attempts, 2, "默认 retries=1 → 共 2 次尝试");
        // 调用侧第一次调用就拿到不可用 + 替代路径，不进多轮重试。
        let feedback =
            tool_feedback_in(&health, "mcp_chrome_script_active_tab").expect("第 1 次必须直返不可用");
        assert!(feedback.contains("不可用"), "{feedback}");
        assert!(feedback.contains("browser"), "{feedback}");
        assert!(feedback.contains("不重试"), "{feedback}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_fields_declare_probe_methods() {
        let raw: serde_json::Value = serde_json::from_str(CONTRACT_TEXT).expect("合同 JSON 可解析");
        for channel in raw["channels"].as_array().expect("channels 数组") {
            let pending = [
                channel["returns"]["truncated"].clone(),
                channel["timeout"]["single_ms"].clone(),
                channel["auth"]["state"].clone(),
            ]
            .iter()
            .any(|value| match value {
                serde_json::Value::String(text) => text.contains("待探测"),
                _ => false,
            });
            if !pending {
                continue;
            }
            let probes = channel["pending_probe"].as_array().cloned().unwrap_or_default();
            assert!(!probes.is_empty(), "{} 标了待探测但没列探测方法", channel["id"]);
            for item in probes {
                let method = item["method"].as_str().unwrap_or_default();
                assert!(!method.trim().is_empty(), "{} 的 pending_probe 缺 method", channel["id"]);
            }
        }
    }
}

#[cfg(test)]
fn tool_feedback_in(health: &Health, name: &str) -> Option<String> {
    let (channel, entry) = down_for_tool(health, name)?;
    Some(feedback(channel, entry))
}

