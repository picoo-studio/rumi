//! Hub endpoint configuration, routing candidates, and per-endpoint tokens.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{self, PREFER_HUB};

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(&['[', ']'][..])
        .to_ascii_lowercase();
    matches!(normalized.as_str(), "localhost" | "127.0.0.1" | "::1")
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreferredHub {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub token: Option<String>,
    /// L2 候选链：主地址连不上时按序再试。缺省为空＝只用主地址（老文件原样可用）。
    #[serde(default)]
    pub fallback: Vec<PreferredHub>,
}

/// hub 缺省端口，候选没写 port 时用它。
pub(crate) const DEFAULT_HUB_PORT: u16 = 8787;

/// 最近成功连过的服务器上限：只用于 `/hub` 列表与快捷切换，不是候选回落链。
const HUB_HISTORY_LIMIT: usize = 10;
const HUB_HISTORY_FILE: &str = "hub-history.json";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HubHistoryFile {
    #[serde(default)]
    servers: Vec<HubHistoryEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HubHistoryEntry {
    host: String,
    port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    token: String,
}

/// 候选链上的一跳：地址加上该地址要用的口令（本机候选换 hub.token）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubCandidate {
    pub host: String,
    pub port: u16,
    pub token: String,
}

/// One target for RPCs. Do not retry on other hubs: a write may already have landed.
pub(crate) fn rpc_target(data: &Path, unavailable: &str) -> Result<HubCandidate, String> {
    let hub = load_preferred_hub(data)?;
    let mut address = hub
        .host
        .as_deref()
        .and_then(rpc_host)
        .map(|host| (host, hub.port.unwrap_or(DEFAULT_HUB_PORT)));
    if address.is_none() {
        address = crate::cli::read_hub_meta(data)
            .and_then(|meta| meta.launch)
            .and_then(|launch| rpc_host(&launch.host).map(|host| (host, launch.port)));
    }
    let (host, port) = address.ok_or_else(|| {
        format!(
            "未配置 Hub 地址（未发现 prefer-hub host，且本机没有可用的 hub 地址），{unavailable}"
        )
    })?;
    let token = hub
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or_else(|| crate::config::hub_token(data))
        .unwrap_or_default();
    Ok(HubCandidate { host, port, token })
}

fn rpc_host(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified())
    {
        return Some("127.0.0.1".into());
    }
    Some(host.to_string())
}

impl HubCandidate {
    pub(crate) fn label(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn same_hub_endpoint(a: &HubCandidate, b: &HubCandidate) -> bool {
    a.port == b.port && a.host.eq_ignore_ascii_case(&b.host)
}

/// 读最近成功连接的服务器，最近在前；缺文件、坏文件都当没有历史，不挡 TUI 启动。
pub(crate) fn load_hub_history(data: &Path) -> Vec<HubCandidate> {
    let path = data.join(HUB_HISTORY_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            crate::log_err_here(&format!("读取 {} 失败: {error}", path.display()));
            return Vec::new();
        }
    };
    let file: HubHistoryFile = match serde_json::from_slice(&bytes) {
        Ok(file) => file,
        Err(error) => {
            crate::log_err_here(&format!(
                "{} 无效，忽略已记录的 hub 列表（{error}）",
                path.display()
            ));
            return Vec::new();
        }
    };
    let mut history: Vec<HubCandidate> = Vec::new();
    for entry in file.servers {
        let host = entry.host.trim();
        let port = entry.port;
        if host.is_empty() || port == 0 || !valid_hub_host(host) {
            continue;
        }
        let candidate = HubCandidate {
            host: host.to_string(),
            port,
            token: entry.token.trim().to_string(),
        };
        if history
            .iter()
            .any(|known| same_hub_endpoint(known, &candidate))
        {
            continue;
        }
        history.push(candidate);
        if history.len() >= HUB_HISTORY_LIMIT {
            break;
        }
    }
    history
}

/// 记一次成功连接：最近连的排最前，按 (host, port) 去重，只留上限条；文件权限 600。
/// 记录内含该服务器的口令，只落在本机数据目录，界面不回声。
pub(crate) fn record_hub_history(
    data: &Path,
    candidate: &HubCandidate,
) -> Result<Vec<HubCandidate>, String> {
    let host = candidate.host.trim();
    if host.is_empty() || candidate.port == 0 || !valid_hub_host(host) {
        return Err(format!("hub 地址不完整，无法记录：{}", candidate.label()));
    }
    let existing = load_hub_history(data);
    let fresh = HubCandidate {
        host: host.to_string(),
        port: candidate.port,
        token: candidate.token.trim().to_string(),
    };
    let mut history = vec![fresh.clone()];
    history.extend(
        existing
            .iter()
            .filter(|known| !same_hub_endpoint(known, &fresh))
            .cloned(),
    );
    history.truncate(HUB_HISTORY_LIMIT);
    if history == existing {
        return Ok(history);
    }
    std::fs::create_dir_all(data).map_err(|e| format!("创建配置目录失败: {e}"))?;
    let path = data.join(HUB_HISTORY_FILE);
    let file = HubHistoryFile {
        servers: history
            .iter()
            .map(|known| HubHistoryEntry {
                host: known.host.clone(),
                port: known.port,
                token: known.token.clone(),
            })
            .collect(),
    };
    let mut text = serde_json::to_string_pretty(&file)
        .map_err(|e| format!("序列化 {HUB_HISTORY_FILE} 失败: {e}"))?;
    text.push('\n');
    let tmp = data.join("hub-history.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入 {HUB_HISTORY_FILE} 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置 {HUB_HISTORY_FILE} 权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 {HUB_HISTORY_FILE} 失败: {e}")
    })?;
    Ok(history)
}

/// 候选链 = 主地址 + `prefer-hub.json` 的 `fallback`（缺省为空，即只用主地址）。
/// 主地址始终在链首；每轮重连都从链首重跑，主 hub 恢复即自然回到主 hub。
/// 按 (host, port) 去重，同一个地址不重复打。
pub(crate) fn hub_candidates(data: &Path, host: &str, port: u16, token: &str) -> Vec<HubCandidate> {
    let preferred = load_preferred_hub(data).unwrap_or_else(|error| {
        crate::log_err_here(&format!("候选链读配置失败，仅用主 hub: {error}"));
        PreferredHub::default()
    });
    let mut candidates = vec![HubCandidate {
        host: host.to_string(),
        port,
        token: token.to_string(),
    }];
    for fallback in &preferred.fallback {
        let Some(fallback_host) = fallback
            .host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
        else {
            continue;
        };
        let candidate = HubCandidate {
            host: fallback_host.to_string(),
            port: fallback.port.unwrap_or(DEFAULT_HUB_PORT),
            token: fallback_token(data, &preferred, fallback, fallback_host, token),
        };
        let duplicate = candidates
            .iter()
            .any(|known| known.host == candidate.host && known.port == candidate.port);
        if !duplicate {
            candidates.push(candidate);
        }
    }
    candidates
}

/// 切候选要同步切口令：本机候选走 `hub.token`，拿主 hub 口令去打本机 hub 会被鉴权拒。
fn fallback_token(
    data: &Path,
    preferred: &PreferredHub,
    fallback: &PreferredHub,
    host: &str,
    main_token: &str,
) -> String {
    let own = |token: Option<&str>| {
        token
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
    };
    if let Some(token) = own(fallback.token.as_deref()) {
        return token;
    }
    if is_loopback_host(host) {
        if let Some(token) = local_hub_token(data) {
            return token;
        }
    }
    own(preferred.token.as_deref()).unwrap_or_else(|| main_token.to_string())
}

pub(crate) fn load_preferred_hub(data: &Path) -> Result<PreferredHub, String> {
    // 合并文件的 prefer_hub 节优先；没有这一节才读单独的 prefer-hub.json。
    let (label, mut hub): (_, PreferredHub) = if let Some(value) = config::section(data, PREFER_HUB)
    {
        let label = format!("{} 的 {} 节", config::CONFIG_FILE, PREFER_HUB.0);
        let hub = serde_json::from_value(value).map_err(|e| {
            format!("{label} 无效（{e}）：仅支持 host/token 字符串、port 整数（1-65535）、fallback 数组")
        })?;
        (label, hub)
    } else {
        let path = data.join(PREFER_HUB.1.expect("prefer_hub 保留 prefer-hub.json 回落"));
        let label = path.display().to_string();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PreferredHub::default());
            }
            Err(e) => return Err(format!("读取 {label} 失败: {e}")),
        };
        let hub = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "{label} 无效（行 {}，列 {}）：仅支持 host/token 字符串、port 整数（1-65535）、fallback 数组",
                e.line(),
                e.column()
            )
        })?;
        (label, hub)
    };
    validate_preferred_hub(&label, &mut hub)?;
    for fallback in &mut hub.fallback {
        validate_preferred_hub(&label, fallback)?;
    }
    Ok(hub)
}

fn validate_preferred_hub(label: &str, hub: &mut PreferredHub) -> Result<(), String> {
    if let Some(host) = &mut hub.host {
        *host = host.trim().to_string();
        if !valid_hub_host(host) {
            return Err(format!(
                "{label} 的 host 无效：须为主机名或 IP，不含协议、端口或路径"
            ));
        }
    }
    if hub.port == Some(0) {
        return Err(format!("{label} 的 port 须为 1-65535"));
    }
    Ok(())
}

/// 本机 hub 的口令口径：先 `hub.token` 再 `token`，都没有就 None（与 fallback 同一套）。
pub(crate) fn local_hub_token(data: &Path) -> Option<String> {
    for name in ["hub.token", "token"] {
        match crate::cli::read_trimmed_token_file(&data.join(name)) {
            Ok(Some(token)) => return Some(token),
            Ok(None) => {}
            Err(_) => {}
        }
    }
    None
}

/// host 只认主机名或 IP：`/hub <host[:port]>` 与 prefer-hub.json 共用这一套规则。
pub(crate) fn valid_hub_host(host: &str) -> bool {
    let is_ip = host.parse::<std::net::IpAddr>().is_ok();
    let is_hostname = !host.is_empty()
        && host.len() <= 253
        && host.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    is_ip || is_hostname
}

/// 写回 prefer-hub.json：只换主地址（host/port/token），原 fallback 数组原样保留，权限 600。
/// 合并文件有 `prefer_hub` 节时这份文件读不到，要不要写由调用方判（这里只负责写）。
pub(crate) fn save_preferred_hub(
    data: &Path,
    host: &str,
    port: u16,
    token: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(data).map_err(|e| format!("创建配置目录失败: {e}"))?;
    let path = data.join(PREFER_HUB.1.expect("prefer_hub 保留 prefer-hub.json 回落"));
    let mut hub: PreferredHub = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} 现在不是合法 JSON（{e}），不覆盖", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PreferredHub::default(),
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    hub.host = Some(host.to_string());
    hub.port = Some(port);
    hub.token = (!token.trim().is_empty()).then(|| token.trim().to_string());
    let mut text = serde_json::to_string_pretty(&hub)
        .map_err(|e| format!("序列化 prefer-hub.json 失败: {e}"))?;
    text.push('\n');
    let tmp = data.join("prefer-hub.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入 prefer-hub.json 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置 prefer-hub.json 权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 prefer-hub.json 失败: {e}")
    })
}
