//! 本机平台细节配置：`~/.rumi/config.json`（不进源码，改完重启生效）。
//! 认三个键：`remote_target`（跨设备回连的 `user@host`）、`remote_tmux`（对端 tmux 的绝对路径）、
//! `agent_name`（会话里自称的名字；由装进来的那层声明，没声明就用 `rumi`）、
//! `mentions_file`（`@` 候选名单：每行一个可 @ 的名字的 JSON 文件；默认 `~/.rumi/executors/collab/agents.json`）。

use std::path::PathBuf;
use std::sync::OnceLock;

fn value(key: &str) -> Option<String> {
    static CONF: OnceLock<serde_json::Value> = OnceLock::new();
    let v = CONF.get_or_init(|| {
        let Some(path) = crate::data_dir().map(|d| d.join("config.json")) else { return serde_json::Value::Null };
        std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(serde_json::Value::Null)
    });
    v.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 跨设备回连目标（user@host）：`RUMI_REMOTE_TARGET` 环境变量优先，其次 `~/.rumi/config.json` 的 `remote_target`；都没有 → None（不做跨设备）。
pub(crate) fn remote_target() -> Option<String> {
    if let Some(v) = std::env::var("RUMI_REMOTE_TARGET").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) { return Some(v); }
    value("remote_target")
}

/// 对端 tmux 可执行路径（ssh 非登录 shell 的 PATH 往往没有 homebrew）：配置缺省用 `tmux`。
pub(crate) fn remote_tmux() -> String { value("remote_tmux").unwrap_or_else(|| "tmux".to_string()) }

/// 会话里自称的名字：`~/.rumi/config.json` 的 `agent_name`（由装进来的那层声明，如 manas）；没声明就用 `rumi`。
pub(crate) fn agent_name() -> String { value("agent_name").unwrap_or_else(|| "rumi".to_string()) }

/// `@` 候选名单文件（JSON，`{"agents":[{"agent_id":"…","host_type":"…","effective_status":"online",…}]}`）：
/// `RUMI_MENTIONS_FILE` 环境变量 > `~/.rumi/config.json` 的 `mentions_file`；都没配 →
/// `<数据目录>/executors/collab/agents.json`（文件不存在就只是没有候选，不报错）。
pub(crate) fn mentions_file() -> Option<PathBuf> {
    let expand = |s: &str| -> PathBuf {
        match s.strip_prefix("~/") {
            Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(s)),
            None => PathBuf::from(s),
        }
    };
    if let Some(v) = std::env::var("RUMI_MENTIONS_FILE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) { return Some(expand(&v)); }
    if let Some(v) = value("mentions_file") { return Some(expand(&v)); }
    crate::data_dir().map(|d| d.join("executors").join("collab").join("agents.json"))
}
