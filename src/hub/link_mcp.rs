use std::path::Path;

use reqwest::Url;
use serde::Deserialize;

const ROUTES_FILE: &str = "link-mcp-routes.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkMcpBinding {
    pub(super) domain: String,
    pub(super) url: String,
    pub(super) node_id: String,
    pub(super) capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct RouteTable {
    routes: Vec<RouteRule>,
}

impl Default for RouteTable {
    fn default() -> Self {
        Self {
            routes: vec![RouteRule {
                domains: vec!["alidocs.dingtalk.com".into()],
                capabilities: vec![
                    "dingtalk-doc*".into(),
                    "dingtalk-aitable*".into(),
                    "dingtalk-*".into(),
                ],
                extractor: Extractor::AlidocsNode,
            }],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct RouteRule {
    domains: Vec<String>,
    capabilities: Vec<String>,
    extractor: Extractor,
}

impl Default for RouteRule {
    fn default() -> Self {
        Self {
            domains: Vec::new(),
            capabilities: Vec::new(),
            extractor: Extractor::None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Extractor {
    #[default]
    None,
    AlidocsNode,
}

pub(super) fn detect(data: &Path, text: &str) -> Option<LinkMcpBinding> {
    let table = load_routes(data);
    let urls = extract_urls(text);
    for url in urls {
        let host = url
            .host_str()?
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let Some(rule) = table
            .routes
            .iter()
            .find(|rule| rule.domains.iter().any(|domain| domain == &host))
        else {
            continue;
        };
        let node_id = match rule.extractor {
            Extractor::None => continue,
            Extractor::AlidocsNode => extract_alidocs_node(&url)?,
        };
        let capabilities: Vec<String> = rule
            .capabilities
            .iter()
            .map(|capability| normalize_capability(capability))
            .filter(|capability| !capability.is_empty())
            .collect();
        if capabilities.is_empty() {
            continue;
        }
        return Some(LinkMcpBinding {
            domain: host,
            url: url.as_str().to_string(),
            node_id,
            capabilities,
        });
    }
    None
}

pub(super) fn devices_for_binding(data: &Path, binding: &LinkMcpBinding) -> Vec<String> {
    let linked = crate::client::device::load_linked_devices(data);
    let mut out = Vec::new();
    for device in linked.devices {
        if linked.mcp_servers.get(&device).is_some_and(|servers| {
            servers
                .iter()
                .any(|server| supports(server, &binding.capabilities))
        }) {
            out.push(device);
        }
    }
    out.sort();
    out.dedup();
    out
}

pub(super) fn device_supports_binding(data: &Path, device: &str, binding: &LinkMcpBinding) -> bool {
    crate::client::device::device_mcp_servers(data, device)
        .iter()
        .any(|server| supports(server, &binding.capabilities))
}

pub(super) fn missing_device_message(
    data: &Path,
    requester_device: Option<&str>,
    binding: &LinkMcpBinding,
) -> String {
    let linked = crate::client::device::load_linked_devices(data);
    let suggested = requester_device
        .filter(|device| !device.trim().is_empty())
        .map(str::to_string)
        .or_else(|| linked.devices.first().cloned())
        .unwrap_or_else(|| "目标执行机器".into());
    format!(
        "待确认：链接 {}（nodeId={}）需要 MCP 能力 {}；当前没有设备声明这些能力。请在 {} 的 ~/.rumi/mcp.json 增加对应 MCP 后再派发",
        binding.url,
        binding.node_id,
        binding.capabilities.join("、"),
        suggested
    )
}

pub(super) fn executor_hint_sentence(data: &Path, text: &str) -> Option<String> {
    let binding = detect(data, text)?;
    Some(format!(
        "执行提示：检测到 {} 链接，请使用 MCP 能力 {} 读取，参数填写 nodeId={}；若读取失败，须回报 MCP 返回的错误码。",
        binding.domain,
        binding.capabilities.join(" / "),
        binding.node_id
    ))
}

fn load_routes(data: &Path) -> RouteTable {
    let path = data.join(ROUTES_FILE);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return RouteTable::default();
    };
    let Ok(mut table) = serde_json::from_str::<RouteTable>(&raw) else {
        return RouteTable::default();
    };
    for rule in &mut table.routes {
        rule.domains = rule
            .domains
            .iter()
            .map(|domain| domain.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|domain| !domain.is_empty())
            .collect();
        rule.domains.sort();
        rule.domains.dedup();
        rule.capabilities = rule
            .capabilities
            .iter()
            .map(|capability| normalize_capability(capability))
            .filter(|capability| !capability.is_empty())
            .collect();
        rule.capabilities.sort();
        rule.capabilities.dedup();
    }
    table
        .routes
        .retain(|rule| !rule.domains.is_empty() && !rule.capabilities.is_empty());
    if table.routes.is_empty() {
        RouteTable::default()
    } else {
        table
    }
}

fn extract_urls(text: &str) -> Vec<Url> {
    text.split_whitespace()
        .filter_map(clean_url_candidate)
        .filter(|candidate| candidate.starts_with("http://") || candidate.starts_with("https://"))
        .filter_map(|candidate| Url::parse(candidate).ok())
        .collect()
}

fn clean_url_candidate(token: &str) -> Option<&str> {
    let trimmed = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '（'
                | '）'
                | '，'
                | '。'
                | '！'
                | '？'
                | '；'
                | ','
                | '.'
                | '!'
                | '?'
                | ';'
        )
    });
    (!trimmed.is_empty()).then_some(trimmed)
}

fn extract_alidocs_node(url: &Url) -> Option<String> {
    if let Some(segments) = url.path_segments() {
        let parts: Vec<_> = segments.collect();
        for index in 0..parts.len() {
            if parts[index] == "nodes" {
                let node = parts.get(index + 1)?.trim();
                if !node.is_empty() {
                    return Some(node.to_string());
                }
            }
        }
    }
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("nodeId") && !value.trim().is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn normalize_capability(raw: &str) -> String {
    let wildcard = raw.trim_end().ends_with('*');
    let base = crate::client::device::normalize_mcp_server(raw.trim_end_matches('*'));
    if base.is_empty() {
        String::new()
    } else if wildcard {
        format!("{base}*")
    } else {
        base
    }
}

fn supports(server: &str, capabilities: &[String]) -> bool {
    let server = crate::client::device::normalize_mcp_server(server);
    if server.is_empty() {
        return false;
    }
    capabilities.iter().any(|capability| {
        if let Some(prefix) = capability.strip_suffix('*') {
            !prefix.is_empty() && server.starts_with(prefix)
        } else {
            server == *capability || server.starts_with(capability)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alidocs_link_extracts_node_id() {
        let data = std::env::temp_dir().join(format!("rumi-link-mcp-{}", crate::protocol::nid()));
        let text = "请整理 https://alidocs.dingtalk.com/i/nodes/G1DKw2zgV2R0ozlktdrx4pYZVB5r9YAn";
        let binding = detect(&data, text).expect("binding");
        assert_eq!(binding.domain, "alidocs.dingtalk.com");
        assert_eq!(binding.node_id, "G1DKw2zgV2R0ozlktdrx4pYZVB5r9YAn");
        assert!(binding
            .capabilities
            .iter()
            .any(|cap| cap == "dingtalk-doc*"));
    }
}
