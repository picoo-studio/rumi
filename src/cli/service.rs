use std::path::{Path, PathBuf};
use std::process::Command;

use crate::client::runner;
use crate::client::ClientOpts;

pub(crate) const HUB_LABEL: &str = "org.rumi.hub";
const RUNNER_LABEL: &str = "org.rumi.runner";

#[derive(Copy, Clone)]
enum Action {
    Install,
    Uninstall,
    Status,
}

#[derive(Copy, Clone)]
enum Target {
    Hub,
    Runner,
}

impl Target {
    fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "hub" => Some(Self::Hub),
            "runner" => Some(Self::Runner),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Runner => "runner",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Hub => HUB_LABEL,
            Self::Runner => RUNNER_LABEL,
        }
    }
}

struct ServiceArgs {
    action: Action,
    target: Option<Target>,
    data: Option<String>,
    host: String,
    port: u16,
    /// `None`＝没给这个参数，缺省跟随 `--port`（同端口复用）；`Some(0)`＝显式关闭。
    http_port: Option<u16>,
    http_allow_ips: Vec<String>,
    token: String,
    token_file: Option<PathBuf>,
    name: Option<String>,
    edit: bool,
    accept_dm: bool,
    explicit_host: bool,
    explicit_port: bool,
    explicit_token: bool,
}

struct ServiceSpec {
    label: &'static str,
    data: PathBuf,
    args: Vec<String>,
}

pub(crate) fn entry(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("{}", usage());
            return 1;
        }
    };
    match parsed.action {
        Action::Install => match install(parsed) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Action::Uninstall => match uninstall(parsed.target) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Action::Status => match status(parsed.target) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
    }
}

fn parse_args(raw: &[String]) -> Result<ServiceArgs, String> {
    if raw.is_empty() || matches!(raw.first().map(String::as_str), Some("-h" | "--help")) {
        return Err("缺少 action（install|uninstall|status）".into());
    }
    let action = match raw[0].as_str() {
        "install" => Action::Install,
        "uninstall" => Action::Uninstall,
        "status" => Action::Status,
        other => return Err(format!("未知 action {other}")),
    };
    let mut target = None;
    let mut i = 1usize;
    if i < raw.len() && !raw[i].starts_with('-') {
        target = Target::from_str(&raw[i]);
        if target.is_none() {
            return Err(format!("未知 target {}", raw[i]));
        }
        i += 1;
    }
    let mut args = ServiceArgs {
        action,
        target,
        data: None,
        host: crate::cli::DEFAULT_CLIENT_HOST.into(),
        port: 8787,
        http_port: None,
        http_allow_ips: Vec::new(),
        token: String::new(),
        token_file: None,
        name: None,
        edit: true,
        accept_dm: true,
        explicit_host: false,
        explicit_port: false,
        explicit_token: false,
    };
    while i < raw.len() {
        match raw[i].as_str() {
            "--data" => {
                i += 1;
                args.data = Some(arg_value(raw, i, "--data")?);
            }
            "--host" => {
                i += 1;
                args.host = arg_value(raw, i, "--host")?;
                args.explicit_host = true;
            }
            "--port" => {
                i += 1;
                args.port = arg_value(raw, i, "--port")?
                    .parse()
                    .map_err(|_| "端口不对".to_string())?;
                args.explicit_port = true;
            }
            "--http-port" => {
                i += 1;
                args.http_port = Some(
                    arg_value(raw, i, "--http-port")?
                        .parse()
                        .map_err(|_| "HTTP 端口不对".to_string())?,
                );
            }
            "--http-allow-ip" => {
                i += 1;
                args.http_allow_ips
                    .push(arg_value(raw, i, "--http-allow-ip")?);
            }
            "--token" => {
                i += 1;
                args.token = arg_value(raw, i, "--token")?;
                args.explicit_token = true;
            }
            "--token-file" => {
                i += 1;
                args.token_file = Some(PathBuf::from(arg_value(raw, i, "--token-file")?));
            }
            "--name" => {
                i += 1;
                args.name = Some(arg_value(raw, i, "--name")?);
            }
            "--chat" => args.edit = false,
            "--edit" => args.edit = true,
            "--no-accept-dm" => args.accept_dm = false,
            "-h" | "--help" => return Err("service 子命令不接受 --help".into()),
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    if args.explicit_token && args.token_file.is_some() {
        return Err("--token-file 不能与 --token 同用".into());
    }
    if matches!(args.target, Some(Target::Hub)) && !args.explicit_host {
        args.host = crate::cli::DEFAULT_HUB_BIND_HOST.into();
    }
    Ok(args)
}

fn arg_value(raw: &[String], i: usize, flag: &str) -> Result<String, String> {
    raw.get(i).cloned().ok_or_else(|| format!("缺少 {flag}"))
}

fn install(args: ServiceArgs) -> Result<(), String> {
    ensure_macos()?;
    let target = args.target.ok_or("install 需要指定 target（hub|runner）")?;
    let spec = build_spec(target, args)?;
    let plist = launch_agent_plist_path(spec.label)?;
    if let Some(parent) = plist.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 LaunchAgents 目录失败: {e}"))?;
    }
    let cwd = std::env::current_dir().map_err(|e| format!("读取当前目录失败: {e}"))?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("service install 需要 HOME")?;
    let xml = plist_xml(
        spec.label,
        &spec.args,
        &cwd,
        &home,
        &spec.data.join(format!("{}.stdout.log", target.as_str())),
        &spec.data.join(format!("{}.stderr.log", target.as_str())),
    );
    std::fs::write(&plist, xml).map_err(|e| format!("写入 plist 失败: {e}"))?;
    let domain = launchd_domain()?;
    let _ = launchctl(["bootout", &domain, &plist.display().to_string()]);
    launchctl(["bootstrap", &domain, &plist.display().to_string()])?;
    launchctl(["kickstart", "-k", &format!("{domain}/{}", spec.label)])?;
    println!("已安装 {}：{}", target.as_str(), plist.display());
    Ok(())
}

fn uninstall(target: Option<Target>) -> Result<(), String> {
    ensure_macos()?;
    let targets = targets_for(target);
    let domain = launchd_domain()?;
    for target in targets {
        let plist = launch_agent_plist_path(target.label())?;
        let _ = launchctl(["bootout", &domain, &plist.display().to_string()]);
        if plist.exists() {
            std::fs::remove_file(&plist)
                .map_err(|e| format!("删除 {} plist 失败: {e}", target.as_str()))?;
        }
        println!("已卸载 {}", target.as_str());
    }
    Ok(())
}

fn status(target: Option<Target>) -> Result<(), String> {
    ensure_macos()?;
    let list = launchctl_list()?;
    for target in targets_for(target) {
        let installed = launch_agent_plist_path(target.label())?.exists();
        let pid = parse_launchctl_pid(&list, target.label());
        let pid = pid
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        println!(
            "{}\tinstalled={}\tpid={}",
            target.as_str(),
            if installed { "yes" } else { "no" },
            pid
        );
    }
    Ok(())
}

fn targets_for(target: Option<Target>) -> Vec<Target> {
    target.map_or_else(|| vec![Target::Hub, Target::Runner], |one| vec![one])
}

fn build_spec(target: Target, mut args: ServiceArgs) -> Result<ServiceSpec, String> {
    let data = std::path::absolute(crate::cli::data_dir(args.data.as_deref()))
        .map_err(|e| format!("解析 --data 失败: {e}"))?;
    std::fs::create_dir_all(&data).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let exe = std::env::current_exe()
        .map_err(|e| format!("读取当前可执行路径失败: {e}"))?
        .display()
        .to_string();
    match target {
        Target::Hub => {
            let token_file = resolve_token_file_for_hub(&data, &mut args)?;
            // 没给 --http-port 就跟随 --port（同端口复用）；显式 0 才是关闭。
            let http_port = hub_http_port(&args);
            let mut argv = vec![
                exe,
                "serve".into(),
                "--host".into(),
                args.host,
                "--port".into(),
                args.port.to_string(),
                "--http-port".into(),
                http_port.to_string(),
                "--data".into(),
                data.display().to_string(),
                "--token-file".into(),
                token_file.display().to_string(),
            ];
            for ip in args.http_allow_ips {
                argv.push("--http-allow-ip".into());
                argv.push(ip);
            }
            Ok(ServiceSpec {
                label: target.label(),
                data,
                args: argv,
            })
        }
        Target::Runner => {
            if !args.explicit_host {
                let hub = crate::client::device::load_preferred_hub(&data)?;
                if let Some(host) = hub.host {
                    args.host = host;
                }
                if !args.explicit_port {
                    if let Some(port) = hub.port {
                        args.port = port;
                    }
                }
                if !args.explicit_token && args.token_file.is_none() {
                    if let Some(token) = hub.token {
                        args.token = token;
                    }
                }
            }
            let token_file = resolve_token_file_for_runner(&data, &mut args)?;
            let login_opts = ClientOpts {
                host: args.host.clone(),
                port: args.port,
                token: String::new(),
                host_explicit: true,
                name: args.name,
                allow_tools: true,
                accept_dm: args.accept_dm,
                edit: args.edit,
                data: data.clone(),
            };
            let name = runner::login(&login_opts)?;
            let mut argv = vec![
                exe,
                "runner".into(),
                "--host".into(),
                args.host,
                "--port".into(),
                args.port.to_string(),
                "--name".into(),
                name,
                "--data".into(),
                data.display().to_string(),
                "--token-file".into(),
                token_file.display().to_string(),
            ];
            if args.edit {
                argv.push("--edit".into());
            } else {
                argv.push("--chat".into());
            }
            if !args.accept_dm {
                argv.push("--no-accept-dm".into());
            }
            Ok(ServiceSpec {
                label: target.label(),
                data,
                args: argv,
            })
        }
    }
}

fn resolve_token_file_for_hub(data: &Path, args: &mut ServiceArgs) -> Result<PathBuf, String> {
    if let Some(path) = args.token_file.take() {
        return std::path::absolute(path).map_err(|e| format!("解析 --token-file 失败: {e}"));
    }
    let fallback = data.join("hub.token");
    if !args.token.is_empty() {
        write_secret_file(&fallback, &args.token)?;
        return Ok(fallback);
    }
    if fallback.is_file() {
        return Ok(fallback);
    }
    Err("hub install 需要 --token-file，或 --token，或已存在的数据目录 hub.token".into())
}

fn resolve_token_file_for_runner(data: &Path, args: &mut ServiceArgs) -> Result<PathBuf, String> {
    if let Some(path) = args.token_file.take() {
        return std::path::absolute(path).map_err(|e| format!("解析 --token-file 失败: {e}"));
    }
    let fallback = data.join("runner.token");
    if !args.token.is_empty() {
        write_secret_file(&fallback, &args.token)?;
        return Ok(fallback);
    }
    if fallback.is_file() {
        return Ok(fallback);
    }
    Err(
        "runner install 缺少口令来源：请传 --token-file 或 --token，或先配置 prefer-hub token"
            .into(),
    )
}

fn write_secret_file(path: &Path, token: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建口令目录失败: {e}"))?;
    }
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(
            ".{}.{}.tmp",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("token"),
            std::process::id()
        ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|e| format!("创建口令文件失败: {e}"))?;
    use std::io::Write;
    file.write_all(token.as_bytes())
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("保存口令文件失败: {e}")
        })
}

fn plist_xml(
    label: &str,
    args: &[String],
    cwd: &Path,
    home: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> String {
    let xml = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    };
    let arguments = args
        .iter()
        .map(|arg| format!("<string>{}</string>", xml(arg)))
        .collect::<Vec<_>>()
        .join("\n");
    let keepalive = if label == RUNNER_LABEL {
        ""
    } else {
        "<key>KeepAlive</key><true/>\n"
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <plist version=\"1.0\"><dict>\n\
        <key>Label</key><string>{}</string>\n\
        <key>ProgramArguments</key><array>{}</array>\n\
        <key>WorkingDirectory</key><string>{}</string>\n\
        <key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string>\
        <key>PATH</key><string>{}</string></dict>\n\
        <key>StandardOutPath</key><string>{}</string>\n\
        <key>StandardErrorPath</key><string>{}</string>\n\
        <key>RunAtLoad</key><true/>\n\
        {keepalive}\
        </dict></plist>\n",
        xml(label),
        arguments,
        xml(&cwd.display().to_string()),
        xml(&home.display().to_string()),
        xml(&std::env::var("PATH").unwrap_or_default()),
        xml(&stdout_path.display().to_string()),
        xml(&stderr_path.display().to_string())
    )
}

fn launch_agent_plist_path(label: &str) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("service 需要 HOME")?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist")))
}

fn launchd_domain() -> Result<String, String> {
    let uid = std::env::var("UID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            let out = Command::new("id").arg("-u").output().ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .ok_or("读取 UID 失败")?;
    Ok(format!("gui/{uid}"))
}

fn launchctl_list() -> Result<String, String> {
    let out = Command::new("launchctl")
        .arg("list")
        .output()
        .map_err(|e| format!("执行 launchctl list 失败: {e}"))?;
    if !out.status.success() {
        let stderr = clip_utf8(&out.stderr, 2000);
        return Err(format!("launchctl list 失败: {stderr}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_launchctl_pid(list: &str, label: &str) -> Option<u32> {
    for line in list.lines() {
        let mut cols = line.split_whitespace();
        let Some(pid_col) = cols.next() else {
            continue;
        };
        let _status_col = cols.next();
        let Some(label_col) = cols.next() else {
            continue;
        };
        if label_col != label {
            continue;
        }
        return pid_col.parse::<u32>().ok();
    }
    None
}

fn launchctl(args: [&str; 3]) -> Result<(), String> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("执行 launchctl {} 失败: {e}", args.join(" ")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = clip_utf8(&out.stderr, 2000);
    Err(format!("launchctl {} 失败: {stderr}", args.join(" ")))
}

fn clip_utf8(bytes: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max {
        return text.into_owned();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

fn ensure_macos() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        Ok(())
    } else {
        Err("rumi service 当前仅支持 macOS".into())
    }
}

fn usage() -> &'static str {
    "用法: rumi service <install|uninstall|status> [hub|runner] [--data DIR] [--host HOST] [--port PORT] [--http-port PORT] [--token-file FILE] [--name NAME] [--edit|--chat]\n       install hub 未指定 --host 时默认监听 0.0.0.0，未指定 --http-port 时跟随 --port（同端口复用）；install runner 未指定时默认连 127.0.0.1"
}

/// install hub 写进服务定义的 `--http-port`：没给就跟随 `--port`（同端口复用）。
fn hub_http_port(args: &ServiceArgs) -> u16 {
    args.http_port.unwrap_or(args.port)
}

#[cfg(test)]
mod http_port_default_tests {
    use super::*;

    fn parse(items: &[&str]) -> ServiceArgs {
        parse_args(&items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn install_hub_without_http_port_follows_port() {
        let args = parse(&["install", "hub", "--data", "/tmp/rumi-service-test"]);
        assert_eq!(args.http_port, None);
        assert_eq!(hub_http_port(&args), 8787);

        let args = parse(&[
            "install",
            "hub",
            "--port",
            "18787",
            "--data",
            "/tmp/rumi-service-test",
        ]);
        assert_eq!(hub_http_port(&args), 18787);
    }

    #[test]
    fn install_hub_explicit_zero_disables_http() {
        let args = parse(&[
            "install",
            "hub",
            "--http-port",
            "0",
            "--data",
            "/tmp/rumi-service-test",
        ]);
        assert_eq!(args.http_port, Some(0));
        assert_eq!(hub_http_port(&args), 0);
    }

    #[test]
    fn install_hub_explicit_other_port_opens_separate_listener() {
        let args = parse(&[
            "install",
            "hub",
            "--port",
            "8787",
            "--http-port",
            "9000",
            "--data",
            "/tmp/rumi-service-test",
        ]);
        assert_eq!(hub_http_port(&args), 9000);
    }
}
