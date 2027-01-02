//! 常驻会话自托管：交互启动时把自己放进 tmux 会话（Mac / SMC 共用同一个会话），
//! 免得靠外部 wrapper 脚本——那玩意一被 `rumi update` 装成 launcher 就失效，多端立刻连不上。
//! socket 目录定在 `~/.rumi/tmux`（不碰 `/tmp`），启动前清掉连不上的空壳 socket 自愈。

use std::ffi::OsString;
use std::io::IsTerminal;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

pub(crate) const DEFAULT_SESSION: &str = "rumi";
pub(crate) const LAND_HELP: &str = "用法: rumi land <host> [--port <端口>]（经 ssh 落到那台机器上的常驻会话；不传 --port 就走 ssh 配置里的端口）";

/// 会话名：`RUMI_SESSION` 优先（跨机/跨 tmux 固定同一个会话，历史才连得上），否则 `rumi`。
fn session_name_of(env: Option<&str>) -> String {
    env.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_SESSION).to_string()
}

/// 什么情况下自托管：无参数、stdin/stdout 都是终端、不在 tmux 里、没被 `RUMI_NO_TMUX` 关掉。
fn should_host(no_args: bool, stdio_tty: bool, in_tmux: bool, disabled: bool) -> bool {
    no_args && stdio_tty && !in_tmux && !disabled
}

/// `tmux new-session` 的参数：`-A` 已有会话就 attach、没有就新建；`-s` 会话名；`-c` 保持工作目录。
fn new_session_args(name: &str, cwd: &Path, exe: &Path) -> Vec<OsString> {
    ["new-session", "-A", "-s", name, "-c"].iter().map(OsString::from).chain([cwd.into(), exe.into()]).collect()
}

/// tmux 可执行：`RUMI_TMUX` 指定优先，其次 PATH，再试 Homebrew 的固定位置（非登录 ssh 的 PATH 里常常没有）。
pub(crate) fn tmux_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RUMI_TMUX").map(PathBuf::from).filter(|p| p.is_file()) { return Some(p); }
    let dirs = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&dirs).chain([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")])
        .map(|d| d.join("tmux")).find(|p| p.is_file())
}

/// socket 目录：`~/.rumi/tmux`（`paths.tmux` 可改）——放 `/tmp` 会被系统清理摘掉 socket，留下连不上的空壳。
pub(crate) fn socket_dir() -> Option<PathBuf> { crate::config::dir("tmux", "tmux") }

/// 陈旧 socket 自愈：socket 文件还在但 connect 被拒（server 已不在），删掉它，让 tmux 干净地新建 server。
/// 只有明确 `ECONNREFUSED` 才删，连得上或连不上但原因不明（忙、权限）都保留；不是 socket 的残留文件直接清。
/// tmux 会把 `$TMUX_TMPDIR` 再包一层 `tmux-<uid>/default`，所以两边都看。
fn clear_stale_socket(dir: &Path) -> bool {
    let mut targets = vec![dir.join("default")]; // 旧版把 socket 直接放在目录下
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("tmux-") && entry.path().is_dir() { targets.push(entry.path().join("default")); }
        }
    }
    targets.iter().any(|sock| clear_one(sock))
}

/// 单个 socket：能连上就不动，connect 被拒（或根本不是 socket 的残留文件）就删。
/// 注意：多线程进程里别的线程 fork 子进程的那一刻，listener fd 会被复制进子进程（exec 前 CLOEXEC 不算数），
/// 这个微秒级窗口里 connect 会假成功；判活会误判成「活着」而留到下一次启动再清，不影响清掉的自愈。
fn clear_one(sock: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(sock) else { return false };
    if !meta.file_type().is_socket() { return std::fs::remove_file(sock).is_ok(); }
    match UnixStream::connect(sock) {
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(sock).is_ok(),
        _ => false,
    }
}

/// 裸 `rumi` 的编排：`RUMI_ATTACH` 有值、在终端、不在 tmux 里 → `land` 去那台机器上的常驻会话
///（SMC 这类“只当客户端”的机器就靠这一行配置，不靠会被 update 覆盖的 wrapper）；
/// 否则本机自托管进 tmux 常驻会话。
pub(crate) fn enter() -> anyhow::Result<()> {
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let target = std::env::var("RUMI_ATTACH").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    match target {
        Some(target) if should_attach(true, tty, std::env::var_os("TMUX").is_some(), std::env::var_os("RUMI_NO_ATTACH").is_some()) => land(&[target]),
        _ => host_if_needed(),
    }
}

/// 什么时候去落别人的会话：无参数、在终端、不在 tmux 里、没被 `RUMI_NO_ATTACH` 关掉。
fn should_attach(no_args: bool, stdio_tty: bool, in_tmux: bool, disabled: bool) -> bool {
    no_args && stdio_tty && !in_tmux && !disabled
}

/// 交互启动时自托管进 tmux 常驻会话：成功就 `exec`（本进程被替换，不返回）；条件不满足直接返回，照常直跑 TUI。
pub(crate) fn host_if_needed() -> anyhow::Result<()> {
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !should_host(true, tty, std::env::var_os("TMUX").is_some(), std::env::var_os("RUMI_NO_TMUX").is_some()) { return Ok(()); }
    let name = session_name_of(std::env::var("RUMI_SESSION").ok().as_deref());
    host_local(&name)
}

/// 本机 tmux 常驻会话（`tmux new-session -A -s <名字>`）：exec 进去，成功不返回；没有 tmux 就返回 Ok（照常本地直跑 TUI）。
fn host_local(name: &str) -> anyhow::Result<()> {
    let Some(tmux) = tmux_bin() else { return Ok(()) };
    let exe = std::env::current_exe().context("找不到自己的可执行文件")?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cmd = Command::new(&tmux);
    if let Some(dir) = socket_dir() {
        std::fs::create_dir_all(&dir).ok();
        clear_stale_socket(&dir);
        cmd.env("TMUX_TMPDIR", &dir);
    }
    cmd.env("RUMI_SESSION", name);
    print!("\x1b]0;rumi ({})\x07", host_label());
    let _ = std::io::Write::flush(&mut std::io::stdout());
    cmd.args(new_session_args(name, &cwd, &exe));
    let err = cmd.exec(); // 成功不返回
    Err(anyhow::anyhow!("启动常驻会话失败：{err}"))
}

/// 外层终端标题里的机器名（`rumi (mac)` / `rumi (smc)`）。
fn host_label() -> String {
    let raw = Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let short = raw.split('.').next().unwrap_or_default().to_ascii_lowercase();
    if short.is_empty() { DEFAULT_SESSION.to_string() } else { short }
}

/// `rumi land <host> [--port <端口>]`：ssh 落到那台机器上的常驻会话（不传 `--port` 就完全交给 ssh 配置）。
/// 对端跑的是它自己的 `rumi`（无参数），那台机器上的 rumi 会自己进 tmux 常驻会话。
/// 不带 host 就把候选 host 列出来（`/land` 空参、TUI 候选列表用的是同一份 `land_hosts`）。
pub(crate) fn land(args: &[String]) -> anyhow::Result<()> {
    if args.is_empty() { print!("{}", land_hosts_listing(&land_hosts())); return Ok(()); }
    let (host, port) = match parse_land_args(args)? {
        LandArgs::Help => { println!("{LAND_HELP}"); return Ok(()); }
        LandArgs::Target { host, port } => (host, port),
    };
    let mut child = ssh_cmd(&host, port.as_deref()).spawn().map_err(|err| anyhow::anyhow!("连接远端失败：{err}"))?;
    watch_cmd_v(host, port);
    let status = child.wait().context("远端没有响应")?;
    std::process::exit(status.code().unwrap_or(1));
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LandArgs { Help, Target { host: String, port: Option<String> } }

/// 解析 `land` 的参数（CLI 与 TUI 的 `/land` 共用这一份）：只认一个位置参数 `<host>`，端口不写就不给 ssh 传 `-p`
///（端口、口令、跳板全由 `~/.ssh/config` 决定），`--port` 只在要临时盖掉它时才用。
pub(crate) fn parse_land_args(args: &[String]) -> anyhow::Result<LandArgs> {
    let (mut host, mut port) = (None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(LandArgs::Help),
            "-p" | "--port" => port = Some(it.next().context(LAND_HELP)?.clone()),
            other if other.starts_with('-') => bail!("{LAND_HELP}"),
            other if host.is_none() => host = Some(other.to_string()),
            other => bail!("只有一个目标：{other} 多余（{LAND_HELP}）"),
        }
    }
    let host = host.with_context(|| LAND_HELP.to_string())?;
    Ok(LandArgs::Target { host, port })
}

/// 候选 host：`~/.ssh/config` 里写明的 `Host` 别名（跳过通配 `*`/`?`/`!`，`Include` 不展开）
/// 加可选的 `RUMI_ATTACH`（没写进配置也能落）。只读一次配置文本，不跑 `ssh -G`（不启子进程）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LandHost { pub(crate) alias: String, pub(crate) user: Option<String>, pub(crate) hostname: Option<String>, pub(crate) port: Option<String> }

impl LandHost {
    /// `briefguo@wt.picoo.studio:9802`：ssh 配置里没写的部分不拼；啥都没写就是空串。
    pub(crate) fn detail(&self) -> String {
        if let Some(h) = &self.hostname {
            let user = self.user.as_ref().map(|u| format!("{u}@")).unwrap_or_default();
            let port = self.port.as_ref().map(|p| format!(":{p}")).unwrap_or_default();
            return format!("{user}{h}{port}");
        }
        match (&self.user, &self.port) {
            (Some(u), _) => u.clone(),
            (None, Some(p)) => format!("端口 {p}"),
            _ => String::new(),
        }
    }
}

/// 当前可用的 host 候选（`rumi land` 空参、`/land` 空参、`/land` 后那个候选列表共用这一份）。
pub(crate) fn land_hosts() -> Vec<LandHost> {
    let text = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".ssh/config")).and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    land_hosts_of(&text, std::env::var("RUMI_ATTACH").ok().as_deref())
}

/// 从 ssh 配置文本里抽候选（纯函数，单测直接喂文本）：`Host` 行开新块，块内的 `HostName`/`User`/`Port` 记到该块别名上。
fn land_hosts_of(text: &str, attach: Option<&str>) -> Vec<LandHost> {
    let (mut out, mut block): (Vec<LandHost>, Vec<usize>) = (Vec::new(), Vec::new());
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim(); // 行内注释也切掉
        let mut it = line.split_whitespace();
        let Some(key) = it.next() else { continue };
        let rest: Vec<&str> = it.collect();
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                block.clear();
                for pat in rest.iter().filter(|p| !p.contains('*') && !p.contains('?') && !p.starts_with('!')) {
                    if out.iter().any(|h| &h.alias == pat) { continue; }
                    out.push(LandHost { alias: (*pat).to_string(), user: None, hostname: None, port: None });
                    block.push(out.len() - 1);
                }
            }
            k @ ("hostname" | "user" | "port") => {
                let Some(value) = rest.first() else { continue };
                for i in &block {
                    let h = &mut out[*i];
                    match k { "hostname" => h.hostname = Some((*value).to_string()), "user" => h.user = Some((*value).to_string()), _ => h.port = Some((*value).to_string()) }
                }
            }
            _ => {}
        }
    }
    let attach = attach.map(str::trim).filter(|s| !s.is_empty()).filter(|a| out.iter().all(|h| &h.alias != a));
    if let Some(a) = attach {
        out.insert(0, LandHost { alias: a.to_string(), user: None, hostname: None, port: None });
    }
    out
}

/// `rumi land` 空参的清单：`别名  地址`，一个一行；一个候选都没有就把用法摆出来。
pub(crate) fn land_hosts_listing(hosts: &[LandHost]) -> String {
    if hosts.is_empty() { return format!("{LAND_HELP}\n（~/.ssh/config 里没有可用的 Host 条目）\n"); }
    let mut out = String::from("可用 host（rumi land <host> 落过去）：\n");
    // 别名列固定宽度，地址从同一列起。
    let col = hosts.iter().map(|h| unicode_width::UnicodeWidthStr::width(h.alias.as_str())).max().unwrap_or(0);
    for h in hosts {
        let d = h.detail();
        let pad = col.saturating_sub(unicode_width::UnicodeWidthStr::width(h.alias.as_str()));
        if d.is_empty() { out.push_str(&format!("  {}\n", h.alias)); } else { out.push_str(&format!("  {}{}  {d}\n", h.alias, " ".repeat(pad))); }
    }
    out
}

/// 落到对端的那条 ssh：端口只在给了 `--port` 时才显式 `-p`（否则听 ssh 配置）、
/// `-t` 分配终端、对端执行它自己的 `rumi`（默认 `$HOME/.local/bin/rumi`，`RUMI_REMOTE_BIN` 可改）。
fn ssh_cmd(host: &str, port: Option<&str>) -> Command {
    let remote = std::env::var("RUMI_REMOTE_BIN").unwrap_or_else(|_| "\"$HOME/.local/bin/rumi\"".to_string());
    let mut cmd = Command::new("ssh");
    if let Some(p) = port { cmd.args(["-p", p]); }
    cmd.arg("-t").arg(host).arg(remote);
    cmd
}

/// land 时键盘在这台机器（SMC 这类客户端）：照 TUI 本机那套 CGEvent 读法盯 Cmd+V，
/// 剪贴板只有图时给对端 tmux 发一个 C-v（一次性 ssh，按一次发一次；没有常驻进程、不装外部脚本）；
/// 对端 tmux 由远端自己取（`command -v tmux`，其次 homebrew 常见安装位置），不读本机 `config.json`。
#[cfg(target_os = "macos")]
fn watch_cmd_v(dest: String, port: Option<String>) {
    let session = session_name_of(std::env::var("RUMI_SESSION").ok().as_deref());
    std::thread::spawn(move || {
        let mut was_down = false;
        loop {
            let down = crate::tui::platform::macos_cmd_down() && crate::tui::platform::macos_v_key_down();
            if down && !was_down && crate::tui::platform::macos_window_is_frontmost() && !crate::tui::clipboard::has_text() {
                let mut ssh = Command::new("ssh");
                ssh.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "-o", "ControlMaster=auto", "-o", "ControlPath=%d/.ssh/cm-%r-%h-%p", "-o", "ControlPersist=300"]);
                if let Some(p) = &port { ssh.args(["-p", p]); }
                ssh.arg(&dest).arg(format!(r#"p=$(command -v tmux || ls /opt/homebrew/bin/tmux /usr/local/bin/tmux 2>/dev/null | head -1); [ -n "$p" ] && TMUX_TMPDIR=$HOME/.rumi/tmux "$p" send-keys -t {session} C-v"#));
                let _ = ssh.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
            }
            was_down = down;
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn watch_cmd_v(_dest: String, _port: Option<String>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn land_takes_host_and_leaves_port_to_ssh_config() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_land_args(&args(&["mac-studio-direct"])).unwrap(), LandArgs::Target { host: "mac-studio-direct".into(), port: None }, "只给 host：不给 ssh 传 -p，端口听 ssh 配置");
        assert_eq!(parse_land_args(&args(&["--port", "9802", "briefguo@mac-studio"])).unwrap(), LandArgs::Target { host: "briefguo@mac-studio".into(), port: Some("9802".into()) }, "--port 才显式指定端口");
        assert_eq!(parse_land_args(&args(&["-p", "2222", "h"])).unwrap(), LandArgs::Target { host: "h".into(), port: Some("2222".into()) });
        assert_eq!(parse_land_args(&args(&["h", "--help"])).unwrap(), LandArgs::Help);
        assert!(parse_land_args(&args(&[])).is_err(), "没有 host 要报错");
        assert!(parse_land_args(&args(&["a", "b"])).is_err(), "只接受一个目标");
        assert!(parse_land_args(&args(&["--port"])).is_err(), "--port 缺值");
        assert!(parse_land_args(&args(&["-x", "h"])).is_err(), "不认识的旗标");
        let argv_of = |port: Option<&str>| ssh_cmd("mac-studio-direct", port).get_args().map(|a| a.to_string_lossy().to_string()).collect::<Vec<_>>();
        let plain = argv_of(None);
        assert_eq!(plain[..2], ["-t", "mac-studio-direct"], "没给端口就不带 -p：{plain:?}");
        assert_eq!(plain.len(), 3, "末尾是对端要执行的 rumi：{plain:?}");
        let explicit = argv_of(Some("9802"));
        assert_eq!(explicit[..4], ["-p", "9802", "-t", "mac-studio-direct"], "给了端口才带 -p：{explicit:?}");
    }

    #[test]
    fn land_hosts_come_from_ssh_config_and_rumi_attach() {
        let cfg = "\nHost mac-studio\n  HostName 100.83.197.97\n  User briefguo\n\nHost mac-studio-direct\n  HostName wt.picoo.studio\n  Port 9802\n\nHost *\n  ServerAliveInterval 30\n\nHost build-* staging # 行内注释\n  User ci\n";
        let hosts = land_hosts_of(cfg, None);
        assert_eq!(hosts.iter().map(|h| h.alias.as_str()).collect::<Vec<_>>(), vec!["mac-studio", "mac-studio-direct", "staging"], "通配条目不当候选");
        assert_eq!(hosts[0].detail(), "briefguo@100.83.197.97", "User@HostName");
        assert_eq!(hosts[1].detail(), "wt.picoo.studio:9802", "没写 User 就只拼 HostName:Port");
        assert_eq!(hosts[2].detail(), "ci", "只写 User 就只有 User");
        let with_attach = land_hosts_of(cfg, Some("briefguo@mac-studio"));
        assert_eq!(with_attach[0].alias, "briefguo@mac-studio", "RUMI_ATTACH 排在第一条");
        assert_eq!(with_attach.len(), hosts.len() + 1);
        let dup = land_hosts_of(cfg, Some("mac-studio"));
        assert_eq!(dup.len(), hosts.len(), "已在配置里就不重复列");
        assert!(land_hosts_listing(&[]).contains("没有可用的 Host 条目"), "一个都没有时给用法");
        let text = land_hosts_listing(&hosts);
        assert!(text.contains("  mac-studio-direct  wt.picoo.studio:9802"), "清单带别名与地址：{text}");
    }

    #[test]
    fn attaches_only_when_target_is_configured() {
        assert!(should_attach(true, true, false, false), "设了 RUMI_ATTACH + 终端 + 不在 tmux → 去落对端会话");
        assert!(!should_attach(false, true, false, false), "带参数不接（update / send / headless）");
        assert!(!should_attach(true, false, false, false), "非交互不接");
        assert!(!should_attach(true, true, true, false), "已在 tmux 里不接");
        assert!(!should_attach(true, true, false, true), "RUMI_NO_ATTACH 关掉");
    }

    #[test]
    fn hosts_only_on_bare_interactive_start() {
        assert!(should_host(true, true, false, false), "裸 `rumi` + 终端 + 不在 tmux → 自托管");
        assert!(!should_host(false, true, false, false), "带子命令/参数不进 tmux（update、send、headless 都直跑）");
        assert!(!should_host(true, false, false, false), "非交互（管道/脚本）不进 tmux");
        assert!(!should_host(true, true, true, false), "已在 tmux 里不再套一层");
        assert!(!should_host(true, true, false, true), "RUMI_NO_TMUX 关掉自托管");
    }

    #[test]
    fn session_name_follows_env_and_falls_back() {
        assert_eq!(session_name_of(Some("rumi")), "rumi");
        assert_eq!(session_name_of(Some("  work  ")), "work", "两端去空白");
        assert_eq!(session_name_of(Some("   ")), DEFAULT_SESSION, "空白退回默认");
        assert_eq!(session_name_of(None), DEFAULT_SESSION);
    }

    #[test]
    fn new_session_args_attach_or_create_in_place() {
        let args = new_session_args("rumi", Path::new("/Users/x"), Path::new("/usr/local/bin/rumi"));
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, vec!["new-session", "-A", "-s", "rumi", "-c", "/Users/x", "/usr/local/bin/rumi"], "已有会话 attach、没有就新建，并保持工作目录");
    }

    /// 清到成功为止（最多 50 次、间隔 2ms）：并行跑单测时别的线程 spawn 子进程，
    /// fork 那一瞬会把本进程的 listener fd 复制走（exec 前 CLOEXEC 还没生效），窗口里 connect 假成功 → 不动；
    /// 等子进程 exec 后 fd 关掉，下一次就正常判成空壳清掉。
    fn cleared(dir: &Path) -> bool {
        for _ in 0..50 {
            if clear_stale_socket(dir) { return true; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        false
    }

    #[test]
    fn stale_socket_is_removed_but_live_one_kept() {
        let dir = std::env::temp_dir().join(format!("rumi-tmux-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("default");
        // 空壳 socket：listener 已经没了，文件还在 → connect 被拒 → 清掉。
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert!(sock.exists(), "listener 关掉后 socket 文件还在");
        assert!(cleared(&dir), "空壳 socket 应被清掉");
        assert!(!sock.exists());
        // 不是 socket 的残留文件：也清。
        std::fs::write(&sock, b"junk").unwrap();
        assert!(cleared(&dir), "非 socket 的残留文件应被清掉");
        // tmux 实际的 socket 在 tmux-<uid>/default（$TMUX_TMPDIR 再包一层）：同样要自愈。
        let nested = dir.join(format!("tmux-{}", std::process::id() % 1000));
        std::fs::create_dir_all(&nested).unwrap();
        drop(std::os::unix::net::UnixListener::bind(nested.join("default")).unwrap());
        assert!(cleared(&dir), "tmux-<uid>/default 空壳也要清");
        assert!(!nested.join("default").exists());
        // 活着的 listener：不能动。
        let live = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!clear_stale_socket(&dir), "活着的 socket 不能删");
        assert!(sock.exists());
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
