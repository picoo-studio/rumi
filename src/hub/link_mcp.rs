use std::path::Path;

use reqwest::Url;
use serde::Deserialize;

const ROUTES_FILE: &str = "link-mcp-routes.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkMcpBinding {
    pub(super) domain: String,
    pub(super) node_id: String,
    pub(super) capabilities: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RouteTable {
    routes: Vec<RouteRule>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RouteRule {
    domains: Vec<String>,
    capabilities: Vec<String>,
    path_marker: Option<String>,
    query_parameter: Option<String>,
}

pub(super) fn detect(data: &Path, text: &str) -> Option<LinkMcpBinding> {
    let table = match load_routes(data) {
        Ok(table) => table,
        Err(error) => {
            crate::log_err(data, &format!("读取链接路由规则失败：{error}"));
            return None;
        }
    };
    for url in crate::links::urls(text) {
        let Some(host) = url.host_str().map(|host| host.trim_end_matches('.')) else {
            continue;
        };
        for rule in table
            .routes
            .iter()
            .filter(|rule| rule.domains.iter().any(|domain| domain == host))
        {
            if let Some(node_id) = extract_id(&url, rule) {
                let capabilities = if rule.capabilities.is_empty() {
                    inferred_capabilities(host)
                } else {
                    rule.capabilities.clone()
                };
                if capabilities.is_empty() {
                    continue;
                }
                return Some(LinkMcpBinding {
                    domain: host.into(),
                    node_id,
                    capabilities,
                });
            }
        }
    }
    None
}

pub(super) fn devices_for_binding(
    servers: &std::collections::BTreeMap<String, Vec<String>>,
    binding: &LinkMcpBinding,
) -> Vec<String> {
    let mut out = Vec::new();
    for (device, list) in servers {
        if list
            .iter()
            .any(|server| supports(server, &binding.capabilities))
        {
            out.push(device.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

pub(super) fn device_supports_binding(
    servers: &std::collections::BTreeMap<String, Vec<String>>,
    device: &str,
    binding: &LinkMcpBinding,
) -> bool {
    servers.get(device).is_some_and(|list| {
        list.iter()
            .any(|server| supports(server, &binding.capabilities))
    })
}

pub(super) fn executor_hint_sentence(
    data: &Path,
    servers: &std::collections::BTreeMap<String, Vec<String>>,
    device: &str,
    text: &str,
) -> Option<String> {
    if device.trim().is_empty() {
        return None;
    }
    let binding = detect(data, text)?;
    if !device_supports_binding(servers, device, &binding) {
        return None;
    }
    Some(crate::prompts::runtime::link_mcp_hint(
        &binding.domain,
        &binding.capabilities,
        &binding.node_id,
    ))
}

fn load_routes(data: &Path) -> std::io::Result<RouteTable> {
    let path = data.join(ROUTES_FILE);
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RouteTable::default())
        }
        Err(error) => return Err(error),
    };
    let mut table: RouteTable = serde_json::from_str(&raw).map_err(std::io::Error::other)?;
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
    for (index, rule) in table.routes.iter().enumerate() {
        if rule.domains.is_empty()
            || ![rule.path_marker.as_deref(), rule.query_parameter.as_deref()]
                .into_iter()
                .flatten()
                .any(|key| !key.trim().is_empty())
        {
            return Err(std::io::Error::other(format!(
                "{ROUTES_FILE}：第 {} 条缺少域名或 ID 规则",
                index + 1
            )));
        }
    }
    Ok(table)
}

fn extract_id(url: &Url, rule: &RouteRule) -> Option<String> {
    let usable = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    };
    if let (Some(marker), Some(mut parts)) = (&rule.path_marker, url.path_segments()) {
        if let Some(id) = parts
            .find(|part| part == marker)
            .and_then(|_| parts.next())
            .filter(|id| usable(id))
        {
            return Some(id.into());
        }
    }
    let parameter = rule.query_parameter.as_deref()?;
    url.query_pairs().find_map(|(key, value)| {
        (key.eq_ignore_ascii_case(parameter) && usable(&value)).then(|| value.into_owned())
    })
}

fn inferred_capabilities(host: &str) -> Vec<String> {
    let label = host.split('.').next().unwrap_or_default();
    let capability = normalize_capability(&format!("{label}*"));
    if capability.trim_end_matches('*').len() < 2 {
        return Vec::new();
    }
    vec![capability]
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
            server == *capability
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_routing_requires_config_and_uses_its_id_and_capability_rules() {
        let data =
            std::env::temp_dir().join(format!("rumi-link-routes-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let url = "https://docs.example/items/abc-17";
        assert!(detect(&data, url).is_none());
        std::fs::write(
                data.join(ROUTES_FILE),
                r#"{"routes":[
                    {"domains":["docs.example"],"capabilities":["reader"],"path_marker":"items"},
                    {"domains":["table.example"],"capabilities":["records-*"],"query_parameter":"id"}
                ]}"#,
            )
            .unwrap();
        assert!(detect(&data, "https://docs.example.other/items/abc-17").is_none());
        let binding = detect(&data, &format!("https://docs.example/other {url}")).unwrap();
        assert_eq!(binding.node_id, "abc-17");
        assert!(supports("reader", &binding.capabilities));
        assert!(!supports("reader-extra", &binding.capabilities));
        let binding = detect(&data, "https://table.example/view?id=table-1").unwrap();
        assert_eq!(binding.node_id, "table-1");
        assert!(supports("records-read", &binding.capabilities));
        std::fs::write(
            data.join(ROUTES_FILE),
            r#"{"routes":[{"domains":["wiki.example"],"path_marker":"p"}]}"#,
        )
        .unwrap();
        let binding = detect(&data, "https://wiki.example/p/node-9").unwrap();
        assert_eq!(binding.node_id, "node-9");
        assert_eq!(binding.capabilities, ["wiki*"]);
        assert!(supports("wiki-reader", &binding.capabilities));
        assert!(!supports("docs-reader", &binding.capabilities));
        std::fs::remove_dir_all(&data).unwrap();
    }
}
