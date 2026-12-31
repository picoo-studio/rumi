//! Platform-specific helpers (macOS clipboard shortcut polling and local clock formatting).

use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn macos_cmd_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        let flags = unsafe { CGEventSourceFlagsState(0) | CGEventSourceFlagsState(1) };
        return flags & (1 << 20) != 0;
    }
    #[allow(unreachable_code)]
    false
}

pub(crate) fn macos_v_key_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceKeyState(state: i32, key: u16) -> u8;
        }
        return unsafe { CGEventSourceKeyState(0, 9) != 0 || CGEventSourceKeyState(1, 9) != 0 };
    }
    #[allow(unreachable_code)]
    false
}

/// 从 `lsappinfo info -only pid` 的输出里取 pid。
/// 实测两种形状：`"pid"=1492`（`-only` 的紧凑形）与整块信息里的 `    pid = 19969 !cgsConnection !signalled`；
/// macOS 27 的整块还会在前面多印 `bundleID` / `bundle path` / `executable path` 几行，
/// 所以按行取「键名就是 pid」那一行，不做整段 split——否则前面几行会把 `s.trim() == "pid"` 的判定带跑。
fn parse_lsappinfo_pid(text: &str) -> Option<i32> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if key.trim().trim_matches('"') != "pid" { return None; }
        value.split_whitespace().next()?.parse().ok()
    })
}

/// 沿 ppid 链向上收集 pid（含自身）：用来认「承载本会话的终端 App」是哪个进程。
#[cfg(target_os = "macos")]
fn ancestor_pids(start: i32) -> Vec<i32> {
    let mut v = vec![start];
    let mut p = start;
    for _ in 0..32 {
        let Ok(out) = std::process::Command::new("ps").args(["-o", "ppid=", "-p", &p.to_string()])
            .stderr(std::process::Stdio::null()).output() else { break };
        let Ok(ppid) = String::from_utf8_lossy(&out.stdout).trim().parse::<i32>() else { break };
        if ppid <= 1 || v.contains(&ppid) { break; }
        v.push(ppid);
        p = ppid;
    }
    v
}

/// macOS：当前最前台 App 的 pid（`lsappinfo front` → `lsappinfo info -only pid`）。
#[cfg(target_os = "macos")]
fn macos_frontmost_pid() -> Option<i32> {
    let front = std::process::Command::new("lsappinfo").arg("front")
        .stderr(std::process::Stdio::null()).output().ok()?;
    let asn = String::from_utf8_lossy(&front.stdout).trim().to_string();
    if asn.is_empty() { return None; }
    let info = std::process::Command::new("lsappinfo").args(["info", "-only", "pid", &asn])
        .stderr(std::process::Stdio::null()).output().ok()?;
    parse_lsappinfo_pid(&String::from_utf8_lossy(&info.stdout))
}

/// Cmd+V 轮询的「当前窗口我才接受」门槛：最前台 App 必须是承载本会话的终端。
/// 判定：最前台 App pid ∈（本进程祖先进程 ∪ 各 tmux client 的祖先进程）；取不到前景 App 时一律不接。
/// 只有真按了 Cmd+V 时才调（内部起 2-3 个子进程），不进热路径。
#[cfg(target_os = "macos")]
pub(crate) fn macos_window_is_frontmost() -> bool {
    let Some(front) = macos_frontmost_pid() else { return false };
    let mut hosts = ancestor_pids(std::process::id() as i32);
    if std::env::var_os("TMUX").is_some()
        && let Some(bin) = crate::session::tmux_bin()
        && let Ok(out) = std::process::Command::new(bin).args(["list-clients", "-F", "#{client_pid}"])
            .stderr(std::process::Stdio::null()).output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Ok(pid) = line.trim().parse::<i32>() { hosts.extend(ancestor_pids(pid)); }
        }
    }
    hosts.contains(&front)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn macos_window_is_frontmost() -> bool { true }

pub(super) fn hhmmss_now() -> String {
    // Local clock formatting via libc localtime_r for crisp HH:MM:SS without extra crates.
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let rem = secs.rem_euclid(86_400);
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        #[repr(C)]
        struct Tm {
            tm_sec: i32, tm_min: i32, tm_hour: i32, tm_mday: i32, tm_mon: i32, tm_year: i32,
            tm_wday: i32, tm_yday: i32, tm_isdst: i32, tm_gmtoff: i64, tm_zone: *const i8,
        }
        let mut tm = std::mem::zeroed::<Tm>();
        if !localtime_r(&secs, &mut tm).is_null() {
            return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        }
    }
    format!("{:02}:{:02}:{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsappinfo_pid_from_info_output() {
        assert_eq!(parse_lsappinfo_pid("    pid = 19969 !cgsConnection !signalled"), Some(19969));
        assert_eq!(parse_lsappinfo_pid("\"pid\"=1492"), Some(1492), "macOS 的 -only 输出带引号");
        assert_eq!(parse_lsappinfo_pid("  [ NULL ]  [ NULL ]"), None);
        assert_eq!(parse_lsappinfo_pid(""), None);
    }

    #[test]
    fn parses_pid_from_full_block_macos27_prints_for_only_pid() {
        // macOS 27 实测：`info -only pid <ASN>` 不再只回一行，前面多印了 bundleID / bundle path / executable path。
        let block = "[ NULL ]  [ NULL ]  \n    bundleID=[ NULL ] \n    bundle path=[ NULL ] \n    executable path=[ NULL ] \n    pid = 29727 !cgsConnection !signalled type=[ NULL ]  flavor=[ NULL ]  Version=[ NULL ]  Arch=!!none \n\n";
        assert_eq!(parse_lsappinfo_pid(block), Some(29727), "取键名为 pid 那一行，不被前面几行带跑");
    }
}
