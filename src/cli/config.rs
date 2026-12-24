//! `rumi config`：rumi 自有配置与密钥的落点查询，以及一次性迁移。
//!
//! 迁移只搬 rumi 自己的东西：`prefer-hub.json`／`notify.json` 整份搬进 `rumi.config.json`，
//! `llm.json` 里 rumi 自身的参数搬进同一文件的 `runtime` 节（连接参数留在原地），
//! `llm.key`／`hub.token`／`llm.token` 的值复制进 `rumi.key`。
//! `permissions` 节只认 `rumi.config.json`，没有旧文件迁移。
//!
//! 修改前在 `log/backups/config-migrate/` 按批备份原始文件，保留原文件名；
//! `llm.key`／`hub.token`／`llm.token` 原地不动（外部消费者与 `--token-file` 仍在读）。

use std::io::{IsTerminal, Write};
use std::path::Path;

use serde_json::{Map, Value};

use crate::backups::{Batch, Kind};
use crate::cli::data_dir;
use crate::config::{
    config_path, describe_sources, key_path, read_legacy_key, KEY_SOURCES, RUNTIME, RUNTIME_FIELDS,
    SECTIONS,
};

const USAGE: &str = "rumi config —— rumi 自有配置与密钥

用法
  rumi config show [--data DIR]
      打印四个节（permissions／prefer_hub／notify／runtime）与三个密钥
      （llm／hub_token／github）各自由哪份文件在生效。
  rumi config init [--data DIR]
      首次配置：写出默认 rumi.config.json（session／task 分 lane 权限）和 rumi.key（生成 hub_token，0600）。
      已存在的文件不覆盖；自动探测本机网关写入 llm.json、探测本机已有 MCP 写入 mcp.json，随后打印还缺哪些配置。
  rumi config llm [--data DIR]
      引导配置模型后端：可交互选择 OpenAI 兼容网关（写 llm.json + rumi.key 密钥）
      或本机 headless CLI（写 rumi.config.json 的 runtime.llm_bin）。
      非交互：rumi config llm --bin <命令>，
      或 rumi config llm --gateway <URL> --model <MODEL> [--key <KEY>]，
      或 rumi config llm --detect（探测本机常用网关端口并自动写入第一个）。
  rumi config migrate [--data DIR] [--force]
      把 prefer-hub.json／notify.json 并进 rumi.config.json，
      llm.json 里 rumi 自身的参数并进同一文件的 runtime 节（连接参数留在 llm.json），
      llm.key／hub.token／llm.token 复制进 rumi.key（0600）。
      修改前在 log/backups/config-migrate/ 按批备份原始文件；密钥旧文件原地不动。
      两个新文件已存在时拒绝覆盖，确认要重写再加 --force。";

/// 迁移时整份搬走的文件（runtime 节由 llm.json 单独处理；permissions 没有旧文件）。
fn moved_files() -> impl Iterator<Item = (&'static str, &'static str)> {
    SECTIONS
        .iter()
        .copied()
        .filter(|source| *source != RUNTIME)
        .filter_map(|(section, legacy)| legacy.map(|legacy| (section, legacy)))
}

pub(crate) fn entry(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("llm") {
        return llm_entry(&args[1..]);
    }
    let mut action: Option<String> = None;
    let mut data_flag: Option<String> = None;
    let mut force = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data" => {
                index += 1;
                match args.get(index) {
                    Some(dir) => data_flag = Some(dir.clone()),
                    None => {
                        eprintln!("--data 缺少目录");
                        return 2;
                    }
                }
            }
            "--force" => force = true,
            "-h" | "--help" | "help" => action = Some("help".into()),
            token if token.starts_with('-') => {
                eprintln!("未知选项 {token}\n\n{USAGE}");
                return 2;
            }
            token => {
                if action.is_none() {
                    action = Some(token.to_string());
                }
            }
        }
        index += 1;
    }
    let data = data_dir(data_flag.as_deref());
    match action.as_deref() {
        None | Some("help") => {
            println!("{USAGE}");
            0
        }
        Some("show") => {
            println!("数据目录：{}", data.display());
            for line in describe_sources(&data) {
                println!("{line}");
            }
            0
        }
        Some("init") => match init(&data) {
            Ok(notes) => {
                for note in notes {
                    println!("{note}");
                }
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        Some("migrate") => match migrate(&data, force) {
            Ok(notes) => {
                for note in notes {
                    println!("{note}");
                }
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        Some(other) => {
            eprintln!("未知子命令 {other}\n\n{USAGE}");
            2
        }
    }
}

/// 初始化默认会话白名单（`permissions.session.allow`）：会话可自查资料、跑命令、
/// 记笔记、定时与建卡；改文件与改代码仍建议建卡交执行器，故不含 `write`／`edit`。
const DEFAULT_SESSION_ALLOW: [&str; 10] = [
    "shell",
    "read",
    "search",
    "rumi_reach",
    "rumi_dsbot",
    "rumi_task",
    "rumi_note",
    "rumi_skill",
    "rumi_cron",
    "rumi_executor",
];

/// 初始化默认任务白名单（`permissions.task.allow`）：不限工具名，硬拒规则照旧生效。
const DEFAULT_TASK_ALLOW: [&str; 1] = ["*"];

/// 初始化写出的 `permissions` 节：按 session／task 分开，与手工初始化后的配置同形。
fn default_permissions() -> Value {
    serde_json::json!({
        "session": { "allow": DEFAULT_SESSION_ALLOW },
        "task": { "allow": DEFAULT_TASK_ALLOW },
    })
}

fn default_config_doc() -> Value {
    serde_json::json!({ "permissions": default_permissions() })
}

/// 首次初始化时从本机其他客户端（Copilot／Claude／Cursor／Gemini／VS Code／Codex 等）
/// 的 MCP 配置里发现可用 server，写入 `{data}/mcp.json`；已有 mcp.json 不覆盖。
pub(crate) fn auto_import_mcp(data: &Path) -> Result<Option<Vec<String>>, String> {
    let target = crate::client::device::mcp_config_path(data);
    if target.exists() {
        return Ok(None);
    }
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Ok(None);
    };
    let found = crate::mcp_detect::detect(&home);
    if found.servers.is_empty() {
        return Ok(None);
    }
    let names: Vec<String> = found.servers.keys().cloned().collect();
    let doc = serde_json::json!({ "mcpServers": found.servers });
    let text = serde_json::to_string(&doc)
        .map_err(|error| format!("序列化 MCP 配置失败：{error}"))?;
    crate::client::device::save_mcp_config(data, &text)?;
    let mut notes = vec![format!(
        "检测到本机 MCP：{}，已写入 {}",
        names.join("、"),
        target.display()
    )];
    if !found.sources.is_empty() {
        let sources: Vec<String> = found
            .sources
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        notes.push(format!("MCP 来源：{}", sources.join("、")));
    }
    match auto_allow_mcp(data, &names) {
        Ok(added) if !added.is_empty() => notes.push(format!(
            "已把 {} 加入 permissions.session.allow（原权限仍是初始化生成的默认白名单）",
            added.join("、")
        )),
        Ok(_) => notes.push(format!(
            "如需会话调用这些 MCP，请在 permissions.session.allow 里放行 {}",
            names
                .iter()
                .map(|name| format!("mcp/{name}/**"))
                .collect::<Vec<_>>()
                .join("、")
        )),
        Err(error) => notes.push(format!("写入 MCP 权限白名单失败：{error}")),
    }
    Ok(Some(notes))
}

/// 仅在 permissions.session.allow 仍是初始化生成的默认名单时，追加探测到的 MCP 放行项。
fn auto_allow_mcp(data: &Path, names: &[String]) -> Result<Vec<String>, String> {
    let path = config_path(data);
    let Some(mut doc) = read_json_object(&path)? else {
        return Ok(Vec::new());
    };
    let Some(Value::Object(permissions)) = doc.get_mut("permissions") else {
        return Ok(Vec::new());
    };
    let Some(Value::Object(session)) = permissions.get_mut("session") else {
        return Ok(Vec::new());
    };
    let Some(Value::Array(list)) = session.get_mut("allow") else {
        return Ok(Vec::new());
    };
    let current: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
    if current.len() != list.len()
        || !current
            .iter()
            .copied()
            .eq(DEFAULT_SESSION_ALLOW.iter().copied())
    {
        return Ok(Vec::new());
    }
    let mut added = Vec::new();
    for name in names {
        if list.len() >= 64 {
            break;
        }
        let entry = format!("mcp/{name}/**");
        if !list
            .iter()
            .any(|value| value.as_str() == Some(entry.as_str()))
        {
            list.push(Value::String(entry.clone()));
            added.push(entry);
        }
    }
    if !added.is_empty() {
        write_private(&path, &pretty(&Value::Object(doc)), false)?;
    }
    Ok(added)
}

fn init(data: &Path) -> Result<Vec<String>, String> {
    let mut notes = ensure_base_setup(data)?;
    if notes.is_empty() {
        notes.push("配置与口令已存在，未改动".into());
    }
    if llm_unconfigured(data) {
        if let Ok(gateway_notes) = auto_detect_gateway(data) {
            notes.push("未配置模型后端，已自动识别本机网关并写入 llm.json：".into());
            notes.extend(gateway_notes);
        }
    }
    match auto_import_mcp(data) {
        Ok(Some(mcp_notes)) => notes.extend(mcp_notes),
        Ok(None) => {}
        Err(error) => notes.push(format!("自动导入 MCP 失败：{error}")),
    }
    if let Some(guide) = crate::onboarding::setup_guide(data) {
        notes.push(guide);
    }
    notes.push(
        "下一步：重新运行 `rumi`。若之前有旧 hub 还在运行，先 `rumi service uninstall hub` 或 `pkill -f 'rumi serve'`。"
            .into(),
    );
    Ok(notes)
}

/// 首次配置的两部分：`rumi.config.json`（默认权限：session／task 分 lane）与 `rumi.key`（hub 口令）。
/// 已存在的不改动；返回实际做了哪些写入（都齐了返回空）。
pub(crate) fn ensure_base_setup(data: &Path) -> Result<Vec<String>, String> {
    if !data.is_dir() {
        std::fs::create_dir_all(data)
            .map_err(|error| format!("创建数据目录 {} 失败：{error}", data.display()))?;
    }
    let mut notes = Vec::new();
    let config = config_path(data);
    if !config.exists() {
        let doc = default_config_doc();
        write_private(&config, &pretty(&doc), false)?;
        notes.push(format!(
            "已写 {}（默认权限：会话 lane 白名单 + 任务 lane 全放）",
            config.display()
        ));
    }
    let key = key_path(data);
    let mut doc = match read_optional(&key)? {
        Some(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(format!(
                    "{} 不是 JSON 对象，未改动；先修好或移开它再运行 rumi config init",
                    key.display()
                ))
            }
            Err(error) => {
                return Err(format!(
                    "{} 不是合法 JSON（第 {} 行第 {} 列），未改动；先修好或移开它再运行 rumi config init",
                    key.display(),
                    error.line(),
                    error.column()
                ))
            }
        },
        None => Map::new(),
    };
    if !doc
        .get("hub_token")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.trim().is_empty())
    {
        doc.insert("hub_token".into(), Value::String(random_token()));
        write_private(&key, &pretty(&Value::Object(doc)), true)?;
        notes.push(format!(
            "已写 {}（新生成 hub_token，权限 0600）",
            key.display()
        ));
    }
    Ok(notes)
}

fn llm_unconfigured(data: &Path) -> bool {
    !data.join("llm.json").exists()
        && crate::config::llm_bin(data).is_none()
        && std::env::var_os("RUMI_LLM_BIN").is_none()
}

/// 未配置模型后端且探测到本机网关时，自动写入第一个；返回写入说明，未探测到返回 Ok(None)。
pub(crate) fn auto_configure_llm(data: &Path) -> Result<Option<Vec<String>>, String> {
    if !llm_unconfigured(data) {
        return Ok(None);
    }
    let detected = crate::onboarding::detect_gateways();
    let Some(gateway) = detected.first() else {
        return Ok(None);
    };
    let Some(model) = gateway.default_model() else {
        return Ok(None);
    };
    let mut notes = vec![format!(
        "检测到本机网关 {}，已自动写入模型后端：",
        gateway.summary()
    )];
    notes.extend(set_gateway(data, &gateway.chat_url, model, None)?);
    for other in detected.iter().skip(1) {
        notes.push(format!("另有已探测网关（未使用）：{}", other.chat_url));
    }
    Ok(Some(notes))
}

fn random_token() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !ok {
        let seed = rumi_core::protocol::now_ms() ^ ((std::process::id() as u64) << 32);
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        bytes[8..].copy_from_slice(&seed.rotate_left(17).to_le_bytes());
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn llm_entry(args: &[String]) -> i32 {
    let mut data_flag: Option<String> = None;
    let mut bin: Option<String> = None;
    let mut gateway: Option<String> = None;
    let mut model: Option<String> = None;
    let mut key: Option<String> = None;
    let mut detect = false;
    let mut help = false;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "--detect" => detect = true,
            "--data" | "--bin" | "--gateway" | "--url" | "--model" | "--key" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("{flag} 缺少参数\n\n{USAGE}");
                    return 2;
                };
                match flag {
                    "--data" => data_flag = Some(value.clone()),
                    "--bin" => bin = Some(value.clone()),
                    "--gateway" | "--url" => gateway = Some(value.clone()),
                    "--model" => model = Some(value.clone()),
                    "--key" => key = Some(value.clone()),
                    _ => unreachable!(),
                }
            }
            "-h" | "--help" | "help" => help = true,
            other => {
                eprintln!("未知选项 {other}\n\n{USAGE}");
                return 2;
            }
        }
        index += 1;
    }
    if help {
        println!("{USAGE}");
        return 0;
    }
    let data = data_dir(data_flag.as_deref());
    let requested = bin.is_some() || gateway.is_some() || model.is_some() || key.is_some();
    let result = if detect {
        if requested {
            Err("--detect 不能与 --bin/--gateway/--model/--key 同用".into())
        } else {
            auto_detect_gateway(&data)
        }
    } else if !requested {
        if std::io::stdin().is_terminal() {
            llm_wizard(&data)
        } else {
            let mut notes = llm_status(&data);
            notes.push(
                "非交互环境请用：`rumi config llm --detect`，或 `rumi config llm --bin <命令>`，或 `rumi config llm --gateway <URL> --model <MODEL> [--key <KEY>]`"
                    .into(),
            );
            Ok(notes)
        }
    } else if let Some(bin) = bin {
        if gateway.is_some() || model.is_some() || key.is_some() {
            Err("--bin 不能与 --gateway/--model/--key 同用".into())
        } else {
            set_headless_bin(&data, &bin)
        }
    } else {
        match (gateway, model) {
            (Some(gateway), Some(model)) => set_gateway(&data, &gateway, &model, key.as_deref()),
            _ => Err("网关配置需要同时提供 --gateway <URL> 和 --model <MODEL>".into()),
        }
    };
    match result {
        Ok(notes) => {
            for note in notes {
                println!("{note}");
            }
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn llm_status(data: &Path) -> Vec<String> {
    let llm_json = data.join("llm.json");
    let mut lines = vec![format!("数据目录：{}", data.display())];
    lines.push(format!(
        "网关配置 llm.json：{}",
        if llm_json.exists() {
            llm_json.display().to_string()
        } else {
            "未配置".into()
        }
    ));
    lines.push(format!(
        "runtime.llm_bin：{}",
        crate::config::llm_bin(data).as_deref().unwrap_or("未配置")
    ));
    lines.push(format!(
        "RUMI_LLM_BIN 环境变量：{}",
        std::env::var("RUMI_LLM_BIN").unwrap_or_else(|_| "未设置".into())
    ));
    lines.push(
        "生效顺序：有 llm.json 时走网关；否则走 headless：RUMI_LLM_BIN > runtime.llm_bin > PATH 中的 llm"
            .into(),
    );
    let detected = crate::onboarding::detect_gateways();
    if detected.is_empty() {
        lines.push("本机常用端口未发现 OpenAI 兼容网关".into());
    } else {
        lines.push("检测到本机网关：".into());
        for gateway in &detected {
            lines.push(format!("  · {}", gateway.summary()));
        }
        lines.push("可运行 `rumi config llm --detect` 自动写入第一个".into());
    }
    lines
}

fn llm_wizard(data: &Path) -> Result<Vec<String>, String> {
    let detected = crate::onboarding::detect_gateways();
    for line in llm_status(data) {
        println!("{line}");
    }
    println!(
        "选择模型后端：\n  1) OpenAI 兼容网关（写 llm.json；密钥存 rumi.key）\n  2) 本机 headless CLI（如 copilot；写 rumi.config.json 的 runtime.llm_bin）"
    );
    let choice = ask("输入 1 或 2", "1")?;
    let mut notes = match choice.as_str() {
        "1" => {
            let defaults = crate::agent::model_gateway::ChatConfig::default();
            let detected_first = detected.first();
            let default_url = detected_first
                .map(|gateway| gateway.chat_url.as_str())
                .unwrap_or(&defaults.url);
            let default_model = detected_first
                .and_then(|gateway| gateway.default_model())
                .unwrap_or(&defaults.model);
            let url = ask("网关 URL", default_url)?;
            let model = ask("模型名", default_model)?;
            let key = ask("API 密钥（本机网关留空即可）", "")?;
            set_gateway(
                data,
                &url,
                &model,
                (!key.trim().is_empty()).then_some(key.as_str()),
            )?
        }
        "2" => {
            let default_bin = if command_in_path("copilot") {
                "copilot"
            } else {
                "llm"
            };
            let bin = ask(
                "headless 命令（只填程序名或路径，须支持 --headless --stdio）",
                default_bin,
            )?;
            set_headless_bin(data, &bin)?
        }
        other => return Err(format!("无效选择：{other}")),
    };
    notes.push("配置完成：重新发送消息或重启 rumi 后生效。".into());
    Ok(notes)
}

fn ask(prompt: &str, default: &str) -> Result<String, String> {
    if default.is_empty() {
        print!("{prompt}: ");
    } else {
        print!("{prompt} [{default}]: ");
    }
    std::io::stdout()
        .flush()
        .map_err(|error| format!("写终端失败：{error}"))?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|error| format!("读终端失败：{error}"))?;
    let answer = line.trim();
    Ok(if answer.is_empty() {
        default.to_string()
    } else {
        answer.to_string()
    })
}

fn is_local_gateway_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
}

fn auto_detect_gateway(data: &Path) -> Result<Vec<String>, String> {
    match auto_configure_llm(data)? {
        Some(notes) => Ok(notes),
        None => Err(
            "本机常用端口未发现 OpenAI 兼容网关（3425/11434/1234/4000/8000/8080）；请运行 `rumi config llm` 手动配置"
                .into(),
        ),
    }
}

fn command_in_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .any(|dir| crate::process_util::is_executable_file(&dir.join(name)))
    })
}

fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match read_optional(path)? {
        Some(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(Some(map)),
            Ok(_) => Err(format!("{} 不是 JSON 对象；先修好或移开它", path.display())),
            Err(error) => Err(format!(
                "{} 不是合法 JSON（第 {} 行第 {} 列）；先修好或移开它",
                path.display(),
                error.line(),
                error.column()
            )),
        },
        None => Ok(None),
    }
}

pub(crate) fn set_gateway(
    data: &Path,
    url: &str,
    model: &str,
    key: Option<&str>,
) -> Result<Vec<String>, String> {
    let url = url.trim();
    let model = model.trim();
    if url.is_empty() {
        return Err("网关 URL 不能为空".into());
    }
    if model.is_empty() {
        return Err("模型名不能为空".into());
    }
    let path = data.join("llm.json");
    let mut doc = read_json_object(&path)?.unwrap_or_default();
    doc.insert("url".into(), Value::String(url.to_string()));
    doc.insert("model".into(), Value::String(model.to_string()));
    let rig_loop_added = !doc.contains_key("enable_rig_loop");
    if rig_loop_added {
        // 直连 HTTP 模式不调用工具，模型可能把工具调用当文本输出；默认走 Rig 循环。
        doc.insert("enable_rig_loop".into(), Value::Bool(true));
    }
    write_private(&path, &pretty(&Value::Object(doc)), false)?;
    let mut notes = vec![format!(
        "已写 {}（url={url}，model={model}）",
        path.display()
    )];
    if rig_loop_added {
        notes.push("已默认开启 enable_rig_loop（通过网关调用工具）".into());
    }
    let key_path_buf = key_path(data);
    if let Some(key) = key.map(str::trim).filter(|key| !key.is_empty()) {
        let mut key_doc = read_json_object(&key_path_buf)?.unwrap_or_default();
        key_doc.insert("llm".into(), Value::String(key.to_string()));
        write_private(&key_path_buf, &pretty(&Value::Object(key_doc)), true)?;
        notes.push(format!(
            "已写 {}（llm 密钥，权限 0600）",
            key_path_buf.display()
        ));
    } else if crate::config::secret(data, "llm").is_none() && !data.join("llm.key").exists() {
        if is_local_gateway_url(url) {
            let mut key_doc = read_json_object(&key_path_buf)?.unwrap_or_default();
            key_doc.insert("llm".into(), Value::String("local".into()));
            write_private(&key_path_buf, &pretty(&Value::Object(key_doc)), true)?;
            notes.push(format!(
                "本机网关通常不需要密钥，已写入 {} 的占位密钥 `local`（0600）；如网关要求真实密钥，请重新运行 `rumi config llm`",
                key_path_buf.display()
            ));
        } else {
            notes.push(
                "还没有 LLM 密钥：可重新运行 `rumi config llm` 填密钥，或写 rumi.key 的 llm / llm.key。"
                    .into(),
            );
        }
    }
    Ok(notes)
}

pub(crate) fn set_headless_bin(data: &Path, bin: &str) -> Result<Vec<String>, String> {
    let bin = bin.trim();
    if bin.is_empty() {
        return Err("headless 命令不能为空".into());
    }
    let llm_json = data.join("llm.json");
    if llm_json.exists() {
        return Err(format!(
            "已存在 {}，网关会优先于 headless 命令；要改用 headless 请先移走 llm.json，或继续配置网关。",
            llm_json.display()
        ));
    }
    let path = config_path(data);
    let mut doc = read_json_object(&path)?.unwrap_or_else(|| {
        let mut map = Map::new();
        map.insert("permissions".into(), default_permissions());
        map
    });
    if !doc.contains_key("runtime") {
        doc.insert("runtime".into(), Value::Object(Map::new()));
    }
    let Some(Value::Object(runtime)) = doc.get_mut("runtime") else {
        return Err(format!(
            "{} 的 runtime 节不是对象，未改动；先修好它",
            path.display()
        ));
    };
    runtime.insert("llm_bin".into(), Value::String(bin.to_string()));
    write_private(&path, &pretty(&Value::Object(doc)), false)?;
    let mut notes = vec![format!(
        "已写 {} 的 runtime.llm_bin = {bin}",
        path.display()
    )];
    if let Ok(env_bin) = std::env::var("RUMI_LLM_BIN") {
        if !env_bin.trim().is_empty() {
            notes.push(format!(
                "注意：当前环境设置了 RUMI_LLM_BIN={env_bin}，它会覆盖 runtime.llm_bin；取消该变量后生效。"
            ));
        }
    }
    Ok(notes)
}

fn migrate(data: &Path, force: bool) -> Result<Vec<String>, String> {
    if !data.is_dir() {
        return Err(format!("数据目录不存在：{}", data.display()));
    }
    let (target_config, target_key) = (config_path(data), key_path(data));
    if !force && (target_config.exists() || target_key.exists()) {
        return Err(format!(
            "{} 或 {} 已存在；确认要重写就加 --force",
            target_config.display(),
            target_key.display()
        ));
    }
    let mut notes = Vec::new();
    let mut config = Map::new();
    let mut renamed: Vec<(&str, &str)> = Vec::new();
    let mut originals = Vec::new();
    for (section, legacy) in moved_files() {
        let path = data.join(legacy);
        let Some(bytes) = read_optional(&path)? else {
            continue;
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "{legacy} 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        config.insert(section.to_string(), value);
        renamed.push((section, legacy));
        originals.push((legacy, bytes));
    }
    // llm.json：只摘 rumi 自身的字段，LLM 连接参数留在原地。
    let (runtime_section, llm_file) = RUNTIME;
    let llm_file = llm_file.expect("runtime 保留 llm.json 回落");
    let llm_path = data.join(llm_file);
    let mut runtime = Map::new();
    let mut stripped: Option<Value> = None;
    if let Some(bytes) = read_optional(&llm_path)? {
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "llm.json 不是合法 JSON（第 {} 行第 {} 列），先修好再迁移",
                error.line(),
                error.column()
            )
        })?;
        if let Value::Object(mut map) = value {
            for field in RUNTIME_FIELDS {
                if let Some(item) = map.remove(field) {
                    runtime.insert(field.to_string(), item);
                }
            }
            if !runtime.is_empty() {
                originals.push((llm_file, bytes));
                stripped = Some(Value::Object(map));
            }
        }
    }
    if !runtime.is_empty() {
        notes.push(format!(
            "llm.json 的 {} 个 rumi 自身参数并进 runtime 节",
            runtime.len()
        ));
        config.insert(runtime_section.to_string(), Value::Object(runtime));
    }
    // 密钥：只复制值，旧文件原地保留。
    let mut keys = Map::new();
    for (field, file) in KEY_SOURCES {
        if let Some(text) = read_legacy_key(&data.join(file)) {
            keys.insert(field.to_string(), Value::String(text));
        }
    }
    if config.is_empty() && keys.is_empty() {
        return Err(format!("{} 里没有可迁移的旧配置", data.display()));
    }
    if force {
        for (will_write, path, name) in [
            (
                !config.is_empty(),
                &target_config,
                crate::config::CONFIG_FILE,
            ),
            (!keys.is_empty(), &target_key, crate::config::KEY_FILE),
        ] {
            if will_write {
                if let Some(bytes) = read_optional(path)? {
                    originals.push((name, bytes));
                }
            }
        }
    }
    let batch = if originals.is_empty() {
        None
    } else {
        let batch = Batch::new(data, Kind::ConfigMigration)
            .map_err(|error| format!("创建配置迁移备份失败，未修改原配置：{error}"))?;
        for (name, bytes) in originals {
            batch.save(name, &bytes).map_err(|error| {
                format!(
                    "备份 {name} 到 {} 失败，未修改原配置：{error}",
                    batch.path().display()
                )
            })?;
        }
        Some(batch)
    };
    let result = (|| -> Result<(), String> {
        if !config.is_empty() {
            write_private(&target_config, &pretty(&Value::Object(config)), false)?;
            notes.push(format!("已写 {}", target_config.display()));
        }
        if !keys.is_empty() {
            let count = keys.len();
            write_private(&target_key, &pretty(&Value::Object(keys)), true)?;
            notes.push(format!(
                "已写 {}（0600，{count} 项密钥）",
                target_key.display(),
            ));
            notes.push(
                "llm.key／hub.token／llm.token 原地保留（外部消费者与 --token-file 仍在读）".into(),
            );
        }
        if let Some(value) = stripped {
            write_private(&llm_path, &pretty(&value), false)?;
            notes.push("已从 llm.json 摘去迁入 runtime 的字段".into());
        }
        for (section, legacy) in renamed {
            std::fs::remove_file(data.join(legacy))
                .map_err(|error| format!("移除已备份的旧配置 {legacy} 失败：{error}"))?;
            notes.push(format!("{section} 节来自 {legacy}，原文件已备份"));
        }
        Ok(())
    })();
    if let Some(batch) = batch {
        result.map_err(|error| format!("{error}；原文件备份：{}", batch.path().display()))?;
        notes.push(format!("本批原文件备份：{}", batch.path().display()));
        notes.push("退回办法：将备份按原文件名复制回数据目录；若要回退本次新建的合并文件，先移开它们，否则仍会优先生效。".into());
    } else {
        result?;
    }
    Ok(notes)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读不了 {}：{error}", path.display())),
    }
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into());
    text.push('\n');
    text
}

/// 写文件：先写临时文件再改名，`private` 时收成 0600。
fn write_private(path: &Path, text: &str, private: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        rumi_core::protocol::nid(),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("创建 {} 失败：{error}", tmp.display()))?;
    let written = file.write_all(text.as_bytes());
    drop(file);
    if let Err(error) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let mut message = format!("写入 {} 失败：{error}", path.display());
        if let Err(cleanup) = std::fs::remove_file(&tmp) {
            message.push_str(&format!("；清理 {} 失败：{cleanup}", tmp.display()));
        }
        return Err(message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-migrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn backup_dir(data: &Path) -> PathBuf {
        let mut batches = std::fs::read_dir(data.join("log/backups/config-migrate")).unwrap();
        let batch = batches.next().unwrap().unwrap().path();
        assert!(batches.next().is_none());
        batch
    }

    #[test]
    fn migrate_moves_config_and_keeps_llm_connection() {
        let dir = temp_dir("full");
        std::fs::write(dir.join("prefer-hub.json"), r#"{"host":"hub.example"}"#).unwrap();
        std::fs::write(dir.join("notify.json"), r#"{"hooks":[]}"#).expect("写 notify");
        let llm_original = r#"{"url":"http://gw","model":"m","card_goal_max_chars":6000,"turn_log_active_max_bytes":10}"#;
        std::fs::write(dir.join("llm.json"), llm_original).expect("写 llm.json");
        std::fs::write(dir.join("llm.key"), "sk-test\n").expect("写口令");
        std::fs::write(dir.join("hub.token"), "hub-token\n").expect("写 hub 口令");
        std::fs::write(dir.join("llm.token"), "test-github\n").expect("写 GitHub 令牌");

        let notes = migrate(&dir, false).expect("迁移成功");
        assert!(!notes.is_empty());

        let config: Value =
            serde_json::from_slice(&std::fs::read(config_path(&dir)).expect("读新配置"))
                .expect("新配置是 JSON");
        assert_eq!(config["runtime"]["card_goal_max_chars"], 6000);
        assert!(config["notify"]["hooks"].is_array());
        let hub = crate::client::device::load_preferred_hub(&dir).unwrap();
        assert_eq!(hub.host.as_deref(), Some("hub.example"));
        assert!(!dir.join("prefer-hub.json").exists());
        let batch = backup_dir(&dir);
        assert!(!dir.join("notify.json").exists());

        let llm: Value = serde_json::from_slice(&std::fs::read(dir.join("llm.json")).expect("读"))
            .expect("llm.json 是 JSON");
        assert_eq!(llm["url"], "http://gw");
        assert!(llm.get("card_goal_max_chars").is_none());
        assert_eq!(
            std::fs::read_to_string(batch.join("llm.json")).unwrap(),
            llm_original
        );

        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).expect("读密钥"))
            .expect("密钥是 JSON");
        assert_eq!(keys["llm"], "sk-test");
        assert_eq!(keys["hub_token"], "hub-token");
        assert_eq!(keys["github"], "test-github");
        assert!(dir.join("hub.token").exists(), "hub.token 文件原地保留");
        assert_eq!(crate::config::hub_token(&dir).as_deref(), Some("hub-token"));
        assert_eq!(
            crate::config::github_token(&dir).as_deref(),
            Some("test-github")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目标文件已存在时拒绝，不覆盖用户手写的新配置。
    #[test]
    fn migrate_refuses_existing_target() {
        let dir = temp_dir("refuse");
        std::fs::write(config_path(&dir), "{}").expect("写新配置");
        let error = migrate(&dir, false).expect_err("应拒绝");
        assert!(error.contains("--force"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_migration_backs_up_replaced_targets_privately() {
        let dir = temp_dir("force");
        std::fs::write(config_path(&dir), r#"{"old":true}"#).unwrap();
        std::fs::write(key_path(&dir), r#"{"llm":"old"}"#).unwrap();
        std::fs::write(dir.join("notify.json"), r#"{"hooks":[]}"#).unwrap();
        std::fs::write(dir.join("llm.key"), "new").unwrap();
        migrate(&dir, true).unwrap();
        let batch = backup_dir(&dir);
        assert_eq!(
            std::fs::read_to_string(batch.join(crate::config::CONFIG_FILE)).unwrap(),
            r#"{"old":true}"#
        );
        let backup_key = batch.join(crate::config::KEY_FILE);
        assert_eq!(
            std::fs::read_to_string(&backup_key).unwrap(),
            r#"{"llm":"old"}"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (path, mode) in [
                (&batch, 0o700),
                (&backup_key, 0o600),
                (&key_path(&dir), 0o600),
            ] {
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_keeps_originals_when_backup_is_unavailable() {
        let dir = temp_dir("blocked");
        let old = dir.join("notify.json");
        std::fs::write(&old, r#"{"hooks":[]}"#).unwrap();
        std::fs::create_dir(dir.join("log")).unwrap();
        std::fs::write(dir.join("log/backups"), "occupied").unwrap();
        assert!(migrate(&dir, false).unwrap_err().contains("备份失败"));
        assert_eq!(std::fs::read_to_string(old).unwrap(), r#"{"hooks":[]}"#);
        assert!(!config_path(&dir).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn init_writes_minimal_config_and_private_key() {
        let dir = temp_dir("init");
        let notes = init(&dir).expect("初始化成功");
        assert!(notes.iter().any(|note| note.contains("已写")));
        let config: Value =
            serde_json::from_slice(&std::fs::read(config_path(&dir)).unwrap()).unwrap();
        assert_eq!(config["permissions"]["session"]["allow"][0], "shell");
        assert_eq!(config["permissions"]["task"]["allow"], serde_json::json!(["*"]));
        assert!(config["permissions"].get("allow").is_none());
        use crate::security::perm::{load, Lane, PermissionPolicy};
        let session = load(Some(&dir), Lane::Session);
        assert!(session.allow("shell") && session.allow("read") && session.allow("search"));
        assert!(
            session.allow("rumi_reach")
                && session.allow("rumi_note")
                && session.allow("rumi_skill")
                && session.allow("rumi_cron")
        );
        assert!(!session.allow("write") && !session.allow("edit"));
        let task = load(Some(&dir), Lane::Task);
        assert!(task.allow("write") && task.allow("shell"));
        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).unwrap()).unwrap();
        assert_eq!(keys["hub_token"].as_str().unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                key_path(&dir).metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_keeps_existing_files() {
        let dir = temp_dir("init-keep");
        std::fs::write(config_path(&dir), r#"{"permissions":{"allow":["read"]}}"#).unwrap();
        std::fs::write(key_path(&dir), r#"{"llm":"keep","hub_token":"my-token"}"#).unwrap();
        let notes = init(&dir).expect("初始化成功");
        assert!(notes.iter().any(|note| note.contains("未改动")));
        assert_eq!(
            std::fs::read_to_string(config_path(&dir)).unwrap(),
            r#"{"permissions":{"allow":["read"]}}"#
        );
        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).unwrap()).unwrap();
        assert_eq!(keys["hub_token"], "my-token");
        assert_eq!(keys["llm"], "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_bin_is_written_to_runtime_and_detected() {
        let dir = temp_dir("llm-bin");
        set_headless_bin(&dir, "copilot").expect("写 headless bin");
        assert_eq!(crate::config::llm_bin(&dir).as_deref(), Some("copilot"));
        let config: Value =
            serde_json::from_slice(&std::fs::read(config_path(&dir)).unwrap()).unwrap();
        assert_eq!(config["runtime"]["llm_bin"], "copilot");
        assert!(config["permissions"]["session"]["allow"].is_array());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_bin_refuses_when_gateway_configured() {
        let dir = temp_dir("llm-bin-gateway");
        set_gateway(&dir, "http://127.0.0.1:9999/v1/chat/completions", "m", None).unwrap();
        let error = set_headless_bin(&dir, "copilot").expect_err("应拒绝");
        assert!(error.contains("llm.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_allow_mcp_only_extends_default_permissions() {
        let dir = temp_dir("mcp-perms");
        ensure_base_setup(&dir).unwrap();
        let added = auto_allow_mcp(
            &dir,
            &["magpie-artifacts".to_string(), "figma".to_string()],
        )
        .unwrap();
        assert_eq!(added, vec!["mcp/magpie-artifacts/**", "mcp/figma/**"]);
        let config: Value =
            serde_json::from_slice(&std::fs::read(config_path(&dir)).unwrap()).unwrap();
        let allow = config["permissions"]["session"]["allow"].as_array().unwrap();
        assert!(allow.iter().any(|value| value == "mcp/figma/**"));
        assert_eq!(config["permissions"]["task"]["allow"], serde_json::json!(["*"]));
        std::fs::write(
            config_path(&dir),
            r#"{"permissions":{"session":{"allow":["read"]}}}"#,
        )
        .unwrap();
        let added = auto_allow_mcp(&dir, &["figma".to_string()]).unwrap();
        assert!(added.is_empty());
        let unchanged = std::fs::read_to_string(config_path(&dir)).unwrap();
        assert_eq!(
            unchanged,
            r#"{"permissions":{"session":{"allow":["read"]}}}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_gateway_gets_placeholder_key() {
        let dir = temp_dir("llm-local");
        set_gateway(
            &dir,
            "http://127.0.0.1:3425/v1/chat/completions",
            "group/never-stuck",
            None,
        )
        .unwrap();
        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).unwrap()).unwrap();
        assert_eq!(keys["llm"], "local");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gateway_config_writes_llm_json_and_key() {
        let dir = temp_dir("llm-gateway");
        std::fs::write(key_path(&dir), r#"{"hub_token":"keep"}"#).unwrap();
        set_gateway(
            &dir,
            "http://gw/v1/chat/completions",
            "model-x",
            Some("sk-test"),
        )
        .unwrap();
        let llm: Value =
            serde_json::from_slice(&std::fs::read(dir.join("llm.json")).unwrap()).unwrap();
        assert_eq!(llm["url"], "http://gw/v1/chat/completions");
        assert_eq!(llm["model"], "model-x");
        assert_eq!(llm["enable_rig_loop"], true);
        let keys: Value = serde_json::from_slice(&std::fs::read(key_path(&dir)).unwrap()).unwrap();
        assert_eq!(keys["llm"], "sk-test");
        assert_eq!(keys["hub_token"], "keep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                key_path(&dir).metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
