//! 从本机常见 MCP 客户端配置里发现可用的 MCP server，供首次初始化写入 `mcp.json`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub(crate) struct Detected {
    pub(crate) servers: BTreeMap<String, Value>,
    pub(crate) sources: Vec<PathBuf>,
    pub(crate) skipped: usize,
}

/// 扫描常见客户端的 MCP 配置，只保留命令/URL 可用、参数文件存在的 server。
pub(crate) fn detect(home: &Path) -> Detected {
    let mut detected = Detected {
        servers: BTreeMap::new(),
        sources: Vec::new(),
        skipped: 0,
    };
    for (path, kind) in candidate_files(home) {
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.len() > 8 * 1024 * 1024 {
            continue;
        }
        let servers = match kind {
            Kind::Json => json_servers(&bytes),
            Kind::CodexToml => String::from_utf8(bytes)
                .ok()
                .map(|text| codex_servers(&text)),
        };
        let Some(servers) = servers else {
            continue;
        };
        let mut used = false;
        for (name, value) in servers {
            if !is_usable(&value) {
                detected.skipped += 1;
                continue;
            }
            if !rumi_core::protocol::valid_name(&name) {
                detected.skipped += 1;
                continue;
            }
            if detected.servers.contains_key(&name) {
                continue;
            }
            detected.servers.insert(name, value);
            used = true;
        }
        if used {
            detected.sources.push(path);
        }
    }
    detected
}

enum Kind {
    Json,
    CodexToml,
}

fn candidate_files(home: &Path) -> Vec<(PathBuf, Kind)> {
    let mut files = Vec::new();
    let mut add = |relative: &str, kind: Kind| {
        files.push((home.join(relative), kind));
    };
    add(".copilot/mcp-config.json", Kind::Json);
    add(".claude.json", Kind::Json);
    add(".claude/settings.json", Kind::Json);
    add(".cursor/mcp.json", Kind::Json);
    add(".gemini/settings.json", Kind::Json);
    add("Library/Application Support/Code/User/mcp.json", Kind::Json);
    add(".config/Code/User/mcp.json", Kind::Json);
    add(
        "Library/Application Support/Claude/claude_desktop_config.json",
        Kind::Json,
    );
    add(".config/Claude/claude_desktop_config.json", Kind::Json);
    add(".codeium/windsurf/mcp_config.json", Kind::Json);
    add(".codex/config.toml", Kind::CodexToml);
    files
}

fn json_servers(bytes: &[u8]) -> Option<BTreeMap<String, Value>> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let root = root.as_object()?;
    let servers = root
        .get("mcpServers")
        .or_else(|| root.get("servers"))?
        .as_object()?;
    Some(
        servers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}

fn is_usable(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.get("disabled").and_then(Value::as_bool) == Some(true)
        || obj.get("enabled").and_then(Value::as_bool) == Some(false)
    {
        return false;
    }
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty());
    if let Some(url) = url {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return false;
        }
    }
    let command = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty());
    if let Some(command) = command {
        if !command_exists(command) {
            return false;
        }
        if args_reference_missing_files(obj.get("args")) {
            return false;
        }
        return true;
    }
    url.is_some()
}

fn command_exists(command: &str) -> bool {
    let expanded = expand_home(command);
    let path = Path::new(&expanded);
    if expanded.contains('/') {
        return crate::process_util::is_executable_file(path);
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .any(|dir| crate::process_util::is_executable_file(&dir.join(&expanded)))
    })
}

fn args_reference_missing_files(args: Option<&Value>) -> bool {
    let Some(args) = args.and_then(Value::as_array) else {
        return false;
    };
    args.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .any(|arg| {
            if !(arg.starts_with('/') || arg.starts_with("~/")) {
                return false;
            }
            let expanded = expand_home(arg);
            if Path::new(&expanded).exists() {
                return false;
            }
            let extension = Path::new(&expanded)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("");
            matches!(
                extension,
                "py" | "js" | "mjs" | "cjs" | "json" | "sh" | "toml" | "yaml" | "yml"
            )
        })
}

fn expand_home(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return Path::new(&home).join(rest).to_string_lossy().into_owned();
        }
    }
    raw.to_string()
}

fn codex_servers(text: &str) -> BTreeMap<String, Value> {
    let mut servers: BTreeMap<String, Value> = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut in_env = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = &line[1..line.len() - 1];
            if let Some(rest) = section.strip_prefix("mcp_servers.") {
                let mut parts = rest.split('.');
                let name = parts.next().unwrap_or("");
                let tail: Vec<&str> = parts.collect();
                if !name.is_empty() && tail.is_empty() {
                    current = Some(unquote_toml_key(name));
                    in_env = false;
                } else if !name.is_empty() && tail == ["env"] {
                    current = Some(unquote_toml_key(name));
                    in_env = true;
                } else {
                    current = None;
                    in_env = false;
                }
            } else {
                current = None;
                in_env = false;
            }
            continue;
        }
        let Some(name) = current.clone() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        let value = value.trim();
        if in_env {
            if let Some(value) = toml_string(value) {
                let entry = servers
                    .entry(name)
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(obj) = entry.as_object_mut() {
                    let env = obj
                        .entry("env")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(env) = env.as_object_mut() {
                        env.insert(key.to_string(), Value::String(value));
                    }
                }
            }
            continue;
        }
        let field = match key {
            "command" => toml_string(value).map(Value::String),
            "url" => toml_string(value).map(Value::String),
            "args" => toml_array(value)
                .map(|items| Value::Array(items.into_iter().map(Value::String).collect())),
            "enabled" => value.parse::<bool>().ok().map(Value::Bool),
            _ => None,
        };
        if let Some(field) = field {
            let entry = servers
                .entry(name)
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(key.to_string(), field);
            }
        }
    }
    servers
}

fn unquote_toml_key(raw: &str) -> String {
    raw.trim().trim_matches('"').trim_matches('\'').to_string()
}

fn toml_string(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with('"') {
        return serde_json::from_str::<String>(raw).ok();
    }
    let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.to_string())
}

fn toml_array(raw: &str) -> Option<Vec<String>> {
    let raw = raw.trim();
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
        return items
            .into_iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect();
    }
    let inner = raw.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == ',' => {
                items.push(current.trim().to_string());
                current.clear();
            }
            None => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        items.push(current.trim().to_string());
    }
    Some(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-mcp-detect-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn echo_server() -> Value {
        serde_json::json!({"command":"/bin/echo","args":["mcp"]})
    }

    #[test]
    fn detects_copilot_and_merges_duplicates() {
        let home = temp_home("copilot");
        std::fs::create_dir_all(home.join(".copilot")).unwrap();
        std::fs::write(
            home.join(".copilot/mcp-config.json"),
            serde_json::json!({"mcpServers":{
                "magpie-artifacts": echo_server(),
                "dead-cmd": {"command":"/definitely/missing/bin"},
                "dead-script": {"command":"/bin/echo","args":["/definitely/missing/mcp.py"]}
            }})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({"mcpServers":{"magpie-artifacts": echo_server()}}).to_string(),
        )
        .unwrap();
        let found = detect(&home);
        assert_eq!(found.servers.len(), 1);
        assert!(found.servers.contains_key("magpie-artifacts"));
        assert_eq!(found.skipped, 2);
        assert_eq!(found.sources.len(), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn detects_vscode_servers_alias_and_codex_toml() {
        let home = temp_home("vscode-codex");
        std::fs::create_dir_all(home.join("Library/Application Support/Code/User")).unwrap();
        std::fs::write(
            home.join("Library/Application Support/Code/User/mcp.json"),
            serde_json::json!({"servers":{"vscode-mcp": echo_server()}}).to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            "[mcp_servers.codex-mcp]\ncommand = \"/bin/echo\"\nargs = [\"mcp\", \"x\"]\n\n[mcp_servers.codex-mcp.env]\nFOO = \"bar\"\n\n[mcp_servers.off]\ncommand = \"/bin/echo\"\nenabled = false\n",
        )
        .unwrap();
        let found = detect(&home);
        assert!(found.servers.contains_key("vscode-mcp"));
        let codex = found.servers.get("codex-mcp").expect("codex mcp");
        assert_eq!(codex["command"], "/bin/echo");
        assert_eq!(codex["args"], serde_json::json!(["mcp", "x"]));
        assert_eq!(codex["env"]["FOO"], "bar");
        assert!(!found.servers.contains_key("off"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
