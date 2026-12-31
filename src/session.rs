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
pub(crate) const ATTACH_HELP: &str = "用法: rumi attach <user@host> [--port <端口>]（经 ssh 接到那台机器上的常驻会话）";
pub(crate) const SWITCH_HELP: &str = "用法: rumi switch [编号|本机|远端|<目标>]（在本机会话与 RUMI_ATTACH 远端之间选一个进去）";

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

/// socket 目录：`~/.rumi/tmux`——放 `/tmp` 会被系统清理摘掉 socket，留下连不上的空壳。
pub(crate) fn socket_dir() -> Option<PathBuf> { crate::data_dir().map(|d| d.join("tmux")) }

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
fn clear_one(sock: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(sock) else { return false };
    if !meta.file_type().is_socket() { return std::fs::remove_file(sock).is_ok(); }
    match UnixStream::connect(sock) {
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(sock).is_ok(),
        _ => false,
    }
}

/// 裸 `rumi` 的编排：`RUMI_ATTACH` 有值、在终端、不在 tmux 里 → ssh 去那台机器上的常驻会话
///（SMC 这类“只当客户端”的机器就靠这一行配置，不靠会被 update 覆盖的 wrapper）；
/// 否则本机自托管进 tmux 常驻会话。
pub(crate) fn enter() -> anyhow::Result<()> {
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let target = std::env::var("RUMI_ATTACH").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    match target {
        Some(target) if should_attach(true, tty, std::env::var_os("TMUX").is_some(), std::env::var_os("RUMI_NO_ATTACH").is_some()) => attach(&[target]),
        _ => host_if_needed(),
    }
}

/// 什么时候去接别人的会话：无参数、在终端、不在 tmux 里、没被 `RUMI_NO_ATTACH` 关掉。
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
    Err(anyhow::anyhow!("启动 tmux 常驻会话失败：{err}"))
}

/// 外层终端标题里的机器名（`rumi (mac)` / `rumi (smc)`）。
fn host_label() -> String {
    let raw = Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let short = raw.split('.').next().unwrap_or_default().to_ascii_lowercase();
    if short.is_empty() { DEFAULT_SESSION.to_string() } else { short }
}

/// `rumi attach <user@host> [--port <端口>]`：ssh 到另一台机器并把它上面的常驻会话接过来。
/// 对端跑的是它自己的 `rumi`（无参数），那台机器上的 rumi 会自己 attach 到同一会话。
pub(crate) fn attach(args: &[String]) -> anyhow::Result<()> {
    let (mut dest, mut port) = (None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => { println!("{ATTACH_HELP}"); return Ok(()); }
            "-p" | "--port" => port = Some(it.next().context(ATTACH_HELP)?.clone()),
            other if other.starts_with('-') => bail!("{ATTACH_HELP}"),
            other if dest.is_none() => dest = Some(other.to_string()),
            _ => bail!("{ATTACH_HELP}"),
        }
    }
    let dest = dest.with_context(|| ATTACH_HELP.to_string())?;
    let remote = std::env::var("RUMI_REMOTE_BIN").unwrap_or_else(|_| "\"$HOME/.local/bin/rumi\"".to_string());
    let mut cmd = Command::new("ssh");
    if let Some(p) = &port { cmd.args(["-p", p]); }
    cmd.arg("-t").arg(&dest).arg(&remote);
    let mut child = cmd.spawn().map_err(|err| anyhow::anyhow!("ssh 启动失败：{err}"))?;
    watch_cmd_v(dest.clone(), port);
    let status = child.wait().context("等 ssh 退出失败")?;
    std::process::exit(status.code().unwrap_or(1));
}

/// `rumi switch [编号|本机|远端|<目标>]`：在本机会话与 `RUMI_ATTACH` 远端之间选一个进去
///（不记环境变量：候选就这两条，带参可直接选）。
pub(crate) fn switch(args: &[String]) -> anyhow::Result<()> {
    if args.iter().any(|a| a == "-h" || a == "--help") { println!("{SWITCH_HELP}"); return Ok(()); }
    let remote = std::env::var("RUMI_ATTACH").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let local_name = session_name_of(std::env::var("RUMI_SESSION").ok().as_deref());
    let choices = switch_choices(remote.as_deref());
    let label = host_label();
    let chosen = match args.first() {
        Some(arg) => pick_choice(arg, &choices, remote.as_deref(), &label).ok_or_else(|| anyhow::anyhow!("没有这个会话：{arg}（{SWITCH_HELP}）"))?,
        None if choices.len() == 1 => 0,
        None => {
            print!("{}", switch_menu(&choices, remote.as_deref(), &local_name, &label));
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            pick_choice(line.trim(), &choices, remote.as_deref(), &label).ok_or_else(|| anyhow::anyhow!("没选到有效会话（{SWITCH_HELP}）"))?
        }
    };
    match &choices[chosen] {
        SwitchChoice::Remote(t) => attach(std::slice::from_ref(t)),
        SwitchChoice::Local => host_local(&local_name),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SwitchChoice { Remote(String), Local }

/// 候选：有 `RUMI_ATTACH` 就先列远端，再列本机（本机永远在）。
fn switch_choices(remote: Option<&str>) -> Vec<SwitchChoice> {
    let mut v: Vec<SwitchChoice> = remote.map(|t| SwitchChoice::Remote(t.to_string())).into_iter().collect();
    v.push(SwitchChoice::Local);
    v
}

fn switch_menu(choices: &[SwitchChoice], remote: Option<&str>, local_name: &str, label: &str) -> String {
    let mut out = String::from("可用会话：\n");
    for (i, c) in choices.iter().enumerate() {
        out.push_str(&match c {
            SwitchChoice::Remote(_) => format!("  {}) 远端  {}\n", i + 1, remote.unwrap_or("")),
            SwitchChoice::Local => format!("  {}) 本机  {}（tmux 会话 {local_name}）\n", i + 1, label),
        });
    }
    out.push_str("选哪个？[回车=第一个] ");
    out
}

/// 把输入解成候选下标：空＝第一个；`1..n`＝编号；`本机`/`local`/主机短名＝本机；`远端`/`remote`/目标名＝远端。
fn pick_choice(input: &str, choices: &[SwitchChoice], remote: Option<&str>, label: &str) -> Option<usize> {
    let s = input.trim();
    if s.is_empty() { return (!choices.is_empty()).then_some(0); }
    if let Ok(n) = s.parse::<usize>() { return (n >= 1 && n <= choices.len()).then(|| n - 1); }
    let low = s.to_lowercase();
    let local = || choices.iter().position(|c| matches!(c, SwitchChoice::Local));
    let remote_idx = || choices.iter().position(|c| matches!(c, SwitchChoice::Remote(_)));
    if matches!(low.as_str(), "local" | "本机" | "loc") || low == label.to_lowercase() { return local(); }
    if matches!(low.as_str(), "remote" | "远端" | "rem") { return remote_idx(); }
    if remote.is_some_and(|r| r.to_lowercase() == low) { return remote_idx(); }
    None
}

/// attach 时键盘在这台机器（SMC 这类客户端）：照 TUI 本机那套 CGEvent 读法盯 Cmd+V，
/// 剪贴板只有图时给对端 tmux 发一个 C-v（一次性 ssh，按一次发一次；没有常驻进程、不装外部脚本）。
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
                ssh.arg(&dest).arg(format!("TMUX_TMPDIR=$HOME/.rumi/tmux {} send-keys -t {session} C-v", crate::config::remote_tmux()));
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
    fn switch_lists_remote_then_local_and_picks_by_number_or_name() {
        let c = switch_choices(Some("mac-studio-direct"));
        assert_eq!(c, vec![SwitchChoice::Remote("mac-studio-direct".into()), SwitchChoice::Local]);
        assert_eq!(pick_choice("", &c, Some("mac-studio-direct"), "smc"), Some(0), "回车＝第一个（远端）");
        assert_eq!(pick_choice(" 2 ", &c, Some("mac-studio-direct"), "smc"), Some(1));
        assert_eq!(pick_choice("1", &c, Some("mac-studio-direct"), "smc"), Some(0));
        assert_eq!(pick_choice("本机", &c, Some("mac-studio-direct"), "smc"), Some(1));
        assert_eq!(pick_choice("local", &c, Some("mac-studio-direct"), "smc"), Some(1));
        assert_eq!(pick_choice("SMC", &c, Some("mac-studio-direct"), "smc"), Some(1), "主机短名也认");
        assert_eq!(pick_choice("远端", &c, Some("mac-studio-direct"), "smc"), Some(0));
        assert_eq!(pick_choice("mac-studio-direct", &c, Some("mac-studio-direct"), "smc"), Some(0));
        assert_eq!(pick_choice("3", &c, Some("mac-studio-direct"), "smc"), None, "编号越界");
        assert_eq!(pick_choice("乱写", &c, Some("mac-studio-direct"), "smc"), None);
        let only_local = switch_choices(None);
        assert_eq!(only_local, vec![SwitchChoice::Local], "没配 RUMI_ATTACH 就只有本机");
        assert_eq!(pick_choice("远端", &only_local, None, "smc"), None);
        assert!(switch_menu(&c, Some("mac-studio-direct"), "rumi", "smc").contains("2) 本机"));
    }

    #[test]
    fn attaches_only_when_target_is_configured() {
        assert!(should_attach(true, true, false, false), "设了 RUMI_ATTACH + 终端 + 不在 tmux → 去接对端会话");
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

    #[test]
    fn stale_socket_is_removed_but_live_one_kept() {
        let dir = std::env::temp_dir().join(format!("rumi-tmux-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("default");
        // 空壳 socket：listener 已经没了，文件还在 → connect 被拒 → 清掉。
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert!(sock.exists(), "listener 关掉后 socket 文件还在");
        assert!(clear_stale_socket(&dir), "空壳 socket 应被清掉");
        assert!(!sock.exists());
        // 不是 socket 的残留文件：也清。
        std::fs::write(&sock, b"junk").unwrap();
        assert!(clear_stale_socket(&dir), "非 socket 的残留文件应被清掉");
        // tmux 实际的 socket 在 tmux-<uid>/default（$TMUX_TMPDIR 再包一层）：同样要自愈。
        let nested = dir.join(format!("tmux-{}", std::process::id() % 1000));
        std::fs::create_dir_all(&nested).unwrap();
        drop(std::os::unix::net::UnixListener::bind(nested.join("default")).unwrap());
        assert!(clear_stale_socket(&dir), "tmux-<uid>/default 空壳也要清");
        assert!(!nested.join("default").exists());
        // 活着的 listener：不能动。
        let live = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(!clear_stale_socket(&dir), "活着的 socket 不能删");
        assert!(sock.exists());
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
