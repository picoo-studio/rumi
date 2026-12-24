//! Model gateway configuration and diagnostics.
//!
//! Provider transport moved to `rumi-runtime` (Rig). This module keeps Rumi's
//! user-facing configuration shape and its proxy/private-network hints.

use std::io;
use std::path::Path;
use std::time::Duration;

use reqwest::Url;
use serde::Deserialize;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ModelError {
    InvalidConfiguration(String),
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ChatConfig {
    pub url: String,
    pub model: String,
    pub model_routing: ModelRouting,
    pub key_file: String,
    /// Optional llm.json override; thinking is disabled by default.
    pub enable_thinking: bool,
    #[serde(default)]
    pub enable_rig_loop: bool,
    /// Model context window in tokens. Conservative default 128K.
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u64,
    /// Tokens reserved for the model reply when checking compaction.
    #[serde(default = "default_reserve_tokens")]
    pub reserve_tokens: u64,
    /// Newest history kept as original text when compacting.
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: u64,
    /// Compact once the request input grows past this many tokens, well before the
    /// model window fills; 0 and absent both mean the default, which is window-only
    /// (the default sits far above any window, so the soft line stays off).
    #[serde(default = "default_compact_at_tokens")]
    pub compact_at_tokens: u64,
    /// Tokens kept verbatim at the head of history when compacting.
    #[serde(default = "default_keep_head_tokens")]
    pub keep_head_tokens: u64,
    /// While a turn runs, clip old tool outputs once history grows past this many
    /// tokens (takes effect earlier if compact_at_tokens is lower).
    #[serde(default = "default_history_trim_at_tokens")]
    pub history_trim_at_tokens: u64,
    /// Characters of a clipped tool output kept as head.
    #[serde(default = "default_tool_result_head_chars")]
    pub tool_result_head_chars: u64,
    /// Character cap for outline/summary. Zero disables rule-note injection in all modes.
    #[serde(default = "default_rule_notes_preamble_max_chars")]
    pub rule_notes_preamble_max_chars: u64,
    /// `full`: complete Markdown bodies (default); `outline`: `##` headings;
    /// `summary`: one 80-char line per note. Unknown values fall back to `full`.
    #[serde(default = "default_rule_notes_preamble_mode")]
    pub rule_notes_preamble_mode: String,
    /// Max characters of a section's leading sentence; 0 keeps heading names only.
    #[serde(default = "default_rule_notes_section_lead_max_chars")]
    pub rule_notes_section_lead_max_chars: u64,
    /// Fallback scope for rule notes; empty uses the current executor name.
    #[serde(default)]
    pub rule_notes_scope: String,
    pub timeout_ms: u64,
    #[serde(default = "default_turn_log_active_max_bytes")]
    pub turn_log_active_max_bytes: u64,
    #[serde(default = "default_turn_log_archive_max_bytes")]
    pub turn_log_archive_max_bytes: u64,
    /// 遗留配置位：公网 IP 探测随直连传输一起退役，字段保留只为兼容旧 `llm.json`。
    #[allow(dead_code)]
    #[serde(default = "default_failure_public_ip_probe_url")]
    pub failure_public_ip_probe_url: String,
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    #[serde(default = "default_shell_timeout_max_secs")]
    pub shell_timeout_max_secs: u64,
    /// 遗留配置位：建卡尺寸软警告已随验收链路删除，账本不再读这个值。
    /// 字段保留只为兼容 `rumi.config.json` 的 runtime 节与旧 `llm.json` 解析
    /// （`config::Runtime::apply` 仍会写它），不再产生任何门禁或警告。
    #[serde(default = "default_card_goal_max_chars")]
    pub card_goal_max_chars: u64,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModelRouting {
    pub session: Option<String>,
    pub background: Option<String>,
    #[serde(rename = "classifier_shadow")]
    _retired_classifier_shadow: Option<serde_json::Value>,
}

impl ModelRouting {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for (lane, model) in [
            ("session", self.session.as_deref()),
            ("background", self.background.as_deref()),
        ] {
            if model.is_some_and(|model| {
                model.is_empty()
                    || model
                        .chars()
                        .any(|ch| ch.is_whitespace() || ch.is_control())
            }) {
                return Err(format!(
                    "llm.json 的 model_routing.{lane} 必须是有效的模型名"
                ));
            }
        }
        Ok(())
    }
}

const DEFAULT_GATEWAY_TIMEOUT_MS: u64 = 120_000;
pub(crate) const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
pub(crate) const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub(crate) const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;
/// 压缩时首部保留原文的预算（方案 B）：会话开头的原始目标与早期结论
/// 逐字保留，不进摘要，避免关键结论随反复重述漂移。
pub(crate) const DEFAULT_KEEP_HEAD_TOKENS: u64 = 4_000;
/// 输入涨过这个数就先压一轮；远大于任何窗口即等于关闭软线，只按窗口余量压。
/// 旧值 48_000 的依据「只压最长 6%」已被 410 次实测推翻：压缩前 p50 58.6K、p90 96.1K，
/// 压缩后仍高于 48K 的占 40.5%，且窗口线命中 0 次——软线成了唯一触发源，长会话逐边界重复压。
/// 现取 1_000_000（≈任何窗口的 8 倍以上）先放到等于关闭，观察一段再定最终值；
/// 需要软线时在 llm.json 显式写 compact_at_tokens 覆盖。
pub(crate) const DEFAULT_COMPACT_AT_TOKENS: u64 = 1_000_000;
/// 回合内历史涨过它就先压旧工具输出（token）；与 compact_at_tokens 取更早者。
pub(crate) const DEFAULT_HISTORY_TRIM_AT_TOKENS: u64 = 48_000;
/// 工具输出被压短时保留的开头字符数。
pub(crate) const DEFAULT_TOOL_RESULT_HEAD_CHARS: u64 = 512;
const DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES: u64 = 200 * 1024 * 1024;
const DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL: &str = "https://api64.ipify.org";
pub(crate) const GATEWAY_NO_PROXY: bool = true;

/// 私网段判定：网关落在这些段里只能直连，任何系统代理都会把它挡在门外。
/// 返回应加进代理 Bypass 的 CIDR，用于给出可执行的修法而不只是描述现象。
fn bypass_cidr(ip: std::net::IpAddr) -> Option<&'static str> {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                Some("127.0.0.0/8")
            } else if o[0] == 100 && (64..128).contains(&o[1]) {
                Some("100.64.0.0/10")
            } else if o[0] == 10 {
                Some("10.0.0.0/8")
            } else if o[0] == 172 && (16..32).contains(&o[1]) {
                Some("172.16.0.0/12")
            } else if o[0] == 192 && o[1] == 168 {
                Some("192.168.0.0/16")
            } else {
                None
            }
        }
        std::net::IpAddr::V6(v6) => v6.is_loopback().then_some("::1/128"),
    }
}

/// 5xx 失败诊断：网关是私网地址时，常见成因是本地代理（SSR/Clash 增强模式）劫持了私网段，
/// 服务端在公网回不到这台机器。只补成因与修法，不改判定。
pub(crate) fn gateway_hint(config: &ChatConfig) -> Option<String> {
    let url = Url::parse(&config.url).ok()?;
    let host = url.host_str()?.to_string();
    let ip: std::net::IpAddr = host.parse().ok()?;
    let cidr = bypass_cidr(ip)?;
    if !GATEWAY_NO_PROXY {
        return None;
    }
    Some(format!(
        "网关 {host} 是私网地址，rumi 已禁用代理；若同时开着系统代理或 SSR/Clash 增强模式，把 {cidr} 加进 Bypass 再试"
    ))
}

fn default_gateway_timeout_ms() -> u64 {
    DEFAULT_GATEWAY_TIMEOUT_MS
}

fn default_context_window_tokens() -> u64 {
    DEFAULT_CONTEXT_WINDOW_TOKENS
}

fn default_reserve_tokens() -> u64 {
    DEFAULT_RESERVE_TOKENS
}

fn default_keep_recent_tokens() -> u64 {
    DEFAULT_KEEP_RECENT_TOKENS
}

fn default_compact_at_tokens() -> u64 {
    DEFAULT_COMPACT_AT_TOKENS
}

fn default_keep_head_tokens() -> u64 {
    DEFAULT_KEEP_HEAD_TOKENS
}

fn default_history_trim_at_tokens() -> u64 {
    DEFAULT_HISTORY_TRIM_AT_TOKENS
}

fn default_tool_result_head_chars() -> u64 {
    DEFAULT_TOOL_RESULT_HEAD_CHARS
}

const DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS: u64 = 5_600;

const DEFAULT_RULE_NOTES_PREAMBLE_MODE: &str = "full";
/// 章节首句截断：0 ＝ 条目只出章节标题。
///
/// 标题已写成判据句（`## 一、<触发条件＋动作>`），首句只是重复，带上去既占预算又把
/// 标题截成半句；关掉后每行都是一条完整判据，且 17 篇全进。
pub(crate) const DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS: u64 = 0;

impl ChatConfig {
    /// 规则笔记开场注入的形态与范围；未知形态用全文。
    /// 本开关只作用于注入表里 `full` 的前缀；`summary` 前缀恒进目录块。
    pub(crate) fn rule_notes_opts(&self) -> crate::agent::rule_notes::RenderOpts {
        use crate::agent::rule_notes::{Mode, RenderOpts};
        let mode = match self
            .rule_notes_preamble_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "summary" => Mode::Summary,
            "outline" => Mode::Outline,
            _ => Mode::Full,
        };
        RenderOpts {
            mode,
            lead_max_chars: usize::try_from(self.rule_notes_section_lead_max_chars)
                .unwrap_or(usize::MAX),
            scope: self.rule_notes_scope.trim().to_ascii_lowercase(),
        }
    }
}

fn default_rule_notes_preamble_mode() -> String {
    DEFAULT_RULE_NOTES_PREAMBLE_MODE.to_string()
}

fn default_rule_notes_section_lead_max_chars() -> u64 {
    DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS
}

fn default_rule_notes_preamble_max_chars() -> u64 {
    DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS
}

fn default_turn_log_active_max_bytes() -> u64 {
    DEFAULT_TURN_LOG_ACTIVE_MAX_BYTES
}

fn default_turn_log_archive_max_bytes() -> u64 {
    DEFAULT_TURN_LOG_ARCHIVE_MAX_BYTES
}

fn default_failure_public_ip_probe_url() -> String {
    if cfg!(test) {
        String::new()
    } else {
        DEFAULT_FAILURE_PUBLIC_IP_PROBE_URL.into()
    }
}

fn default_shell_timeout_secs() -> u64 {
    crate::agent::shell_timeout::DEFAULT_SHELL_TIMEOUT_SECS
}

fn default_shell_timeout_max_secs() -> u64 {
    crate::agent::shell_timeout::DEFAULT_SHELL_TIMEOUT_MAX_SECS
}

/// 遗留默认值（原 `ledger::task::DEFAULT_CARD_GOAL_MAX_CHARS`）：尺寸门禁已删，
/// 这里只为旧配置文件保留可解析的缺省值。
fn default_card_goal_max_chars() -> u64 {
    4000
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            url: "https://llm-gw.maxiot-inc.com/v1/chat/completions".into(),
            model: "sh-Qwen3.8-Flash-Next-FP8".into(),
            model_routing: ModelRouting::default(),
            key_file: "~/.rumi/llm.key".into(),
            enable_thinking: false,
            enable_rig_loop: false,
            context_window_tokens: default_context_window_tokens(),
            reserve_tokens: default_reserve_tokens(),
            keep_recent_tokens: default_keep_recent_tokens(),
            compact_at_tokens: default_compact_at_tokens(),
            keep_head_tokens: default_keep_head_tokens(),
            history_trim_at_tokens: default_history_trim_at_tokens(),
            tool_result_head_chars: default_tool_result_head_chars(),
            rule_notes_preamble_max_chars: default_rule_notes_preamble_max_chars(),
            rule_notes_preamble_mode: default_rule_notes_preamble_mode(),
            rule_notes_section_lead_max_chars: default_rule_notes_section_lead_max_chars(),
            rule_notes_scope: String::new(),
            timeout_ms: default_gateway_timeout_ms(),
            turn_log_active_max_bytes: default_turn_log_active_max_bytes(),
            turn_log_archive_max_bytes: default_turn_log_archive_max_bytes(),
            failure_public_ip_probe_url: default_failure_public_ip_probe_url(),
            shell_timeout_secs: default_shell_timeout_secs(),
            shell_timeout_max_secs: default_shell_timeout_max_secs(),
            card_goal_max_chars: default_card_goal_max_chars(),
        }
    }
}

pub(crate) fn config_from(data: &Path) -> Result<Option<ChatConfig>, String> {
    let bytes = match std::fs::read(
        data.join(crate::config::RUNTIME.1.expect("runtime 保留 llm.json 回落")),
    ) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("llm.json 读不了：{error}")),
    };
    let mut config = serde_json::from_slice::<ChatConfig>(&bytes)
        .map_err(|error| format!("llm.json 格式不对：{error}"))?;
    config.model_routing.validate()?;
    // The runtime section overrides legacy runtime fields in llm.json.
    if let Some(runtime) = crate::config::runtime_with_legacy(data, Some(&bytes)) {
        runtime.apply(&mut config);
    }
    Ok(Some(config))
}

pub(crate) fn gateway_timeout(config: &ChatConfig) -> Result<Duration, ModelError> {
    if !(100..=120_000).contains(&config.timeout_ms) {
        return Err(ModelError::InvalidConfiguration(
            "gateway timeout must be within 100–120000 ms".into(),
        ));
    }
    if config.turn_log_active_max_bytes == 0 || config.turn_log_archive_max_bytes == 0 {
        return Err(ModelError::InvalidConfiguration(
            "turn log cap must be greater than 0".into(),
        ));
    }
    Ok(Duration::from_millis(config.timeout_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_config_reloads_legacy_and_applies_runtime_overrides() {
        let data =
            std::env::temp_dir().join(format!("rumi-model-config-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        assert!(config_from(&data).unwrap().is_none());
        std::fs::write(
            data.join(crate::config::RUNTIME.1.unwrap()),
            r#"{"model":"first","card_goal_max_chars":800,"shell_timeout_secs":42}"#,
        )
        .unwrap();
        assert_eq!(
            config_from(&data).unwrap().unwrap().card_goal_max_chars,
            800
        );

        std::fs::write(
            data.join(crate::config::CONFIG_FILE),
            r#"{"runtime":{"card_goal_max_chars":900}}"#,
        )
        .unwrap();
        std::fs::write(
            data.join(crate::config::RUNTIME.1.unwrap()),
            r#"{"model":"second","card_goal_max_chars":700,"shell_timeout_secs":43}"#,
        )
        .unwrap();
        let config = config_from(&data).unwrap().unwrap();
        assert_eq!(config.model, "second");
        assert_eq!(config.card_goal_max_chars, 900);
        assert_eq!(config.shell_timeout_secs, 43);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn context_budget_keys_parse_default_and_reload_live() {
        let data = std::env::temp_dir().join(format!(
            "rumi-model-budget-config-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let file = data.join(crate::config::RUNTIME.1.unwrap());
        std::fs::write(&file, r#"{"model":"m"}"#).unwrap();
        let defaults = config_from(&data).unwrap().unwrap();
        assert_eq!(defaults.keep_head_tokens, DEFAULT_KEEP_HEAD_TOKENS);
        assert_eq!(
            defaults.history_trim_at_tokens,
            DEFAULT_HISTORY_TRIM_AT_TOKENS
        );
        assert_eq!(
            defaults.tool_result_head_chars,
            DEFAULT_TOOL_RESULT_HEAD_CHARS
        );

        std::fs::write(
            &file,
            r#"{"model":"m","keep_head_tokens":600,"history_trim_at_tokens":30000,"tool_result_head_chars":128}"#,
        )
        .unwrap();
        let tuned = config_from(&data).unwrap().unwrap();
        assert_eq!(tuned.keep_head_tokens, 600);
        assert_eq!(tuned.history_trim_at_tokens, 30_000);
        assert_eq!(tuned.tool_result_head_chars, 128);

        std::fs::write(&file, r#"{"model":"m","history_trim_at_tokens":9000}"#).unwrap();
        assert_eq!(
            config_from(&data).unwrap().unwrap().history_trim_at_tokens,
            9_000
        );
        std::fs::remove_dir_all(data).unwrap();
    }

}
