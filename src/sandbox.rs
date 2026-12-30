//! `run --headless` 的 macOS 沙箱：受 TCC 保护的家目录目录（桌面/文稿/下载/图片/音乐/影片/Library）
//! 在内核层直接拒读拒写，不让 rumi 以自己（未签名、`rumi update` 后 cdhash 就换）的身份去问 TCC。
//! 不依赖谁启动（launchd / Terminal / cron，不借 Terminal 的授权身份），也不靠提示词；子进程（shell、MCP）继承沙箱。

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 防递归：已经进过沙箱的进程不再 re-exec。
pub(crate) const ENV: &str = "RUMI_SANDBOXED";
/// 逃生口：显式 `RUMI_NO_SANDBOX=1` 时不套（调试 / 确实要读受保护目录）。
pub(crate) const SKIP: &str = "RUMI_NO_SANDBOX";
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// 受 TCC 保护、在家目录顶层的目录名；整棵子树拒绝读写（对应 `SystemPolicyDesktop/Documents/DownloadsFolder` 与 App 数据权限）。
pub(crate) const PROTECTED: [&str; 7] = ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Movies", "Library"];

/// profile 里的路径字面量（转义 `\` 与 `"`）。
fn literal(path: &Path) -> String { format!("\"{}\"", path.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"")) }

/// sandbox profile：默认放行（网络、系统库、`~/.rumi` 照常），只拒读写受保护目录。
pub(crate) fn profile(home: &Path) -> String {
    let mut out = String::from("(version 1)\n(allow default)\n(deny file-read* file-write*\n");
    for dir in PROTECTED { out.push_str(&format!("  (subpath {})\n", literal(&home.join(dir)))); }
    out.push_str(")\n");
    out
}

/// `cwd` 是否落在受保护目录内（`~/Documents` 树里）：那种轮次套沙箱会直接不可用，故不套。
fn in_protected(home: &Path, cwd: &Path) -> bool { PROTECTED.iter().any(|d| cwd.starts_with(home.join(d))) }

/// 是否该进沙箱（纯函数便于单测）：已有标记 / 显式跳过 / 非 macOS / `cwd` 在受保护目录 → 否。
fn should_enter(marked: bool, skip: bool, macos: bool, home: &Path, cwd: &Path) -> bool {
    macos && !marked && !skip && !in_protected(home, cwd)
}

/// 还没在沙箱里就 re-exec 自己进 `sandbox-exec`；返回即表示已在沙箱内（或按规则不需要）。exec 失败直接报错，不裸跑。
pub(crate) fn enter(cwd: &Path) -> anyhow::Result<()> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_dir()) else { return Ok(()) };
    if !should_enter(std::env::var_os(ENV).is_some(), std::env::var_os(SKIP).is_some(), cfg!(target_os = "macos"), &home, cwd) { return Ok(()); }
    if !Path::new(SANDBOX_EXEC).is_file() {
        eprintln!("[rumi] 找不到 {SANDBOX_EXEC}，本次 headless 未进沙箱");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let err = Command::new(SANDBOX_EXEC).arg("-p").arg(profile(&home)).arg(&exe).args(args).env(ENV, "1").exec();
    Err(anyhow::anyhow!("无法进入 sandbox-exec（{SANDBOX_EXEC}）：{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf { PathBuf::from("/Users/someone") }

    #[test]
    fn profile_denies_every_protected_dir_and_escapes_quotes() {
        let p = profile(&home());
        assert!(p.starts_with("(version 1)\n(allow default)\n(deny file-read* file-write*\n"));
        for dir in PROTECTED { assert!(p.contains(&format!("(subpath \"/Users/someone/{dir}\")")), "缺 {dir}: {p}"); }
        assert_eq!(literal(Path::new("/a\"b\\c")), "\"/a\\\"b\\\\c\"");
    }

    #[test]
    fn should_enter_only_for_plain_macos_headless_outside_protected_dirs() {
        let h = home();
        assert!(should_enter(false, false, true, &h, &h.join(".rumi")), "默认 headless 要进沙箱");
        assert!(!should_enter(true, false, true, &h, &h.join(".rumi")), "已进过不递归");
        assert!(!should_enter(false, true, true, &h, &h.join(".rumi")), "RUMI_NO_SANDBOX 跳过");
        assert!(!should_enter(false, false, false, &h, &h.join(".rumi")), "非 macOS 不套");
        assert!(!should_enter(false, false, true, &h, &h.join("Documents/GitHub/rumi")), "cwd 在受保护目录里不套");
        assert!(should_enter(false, false, true, &h, &h.join("DocumentsX")), "同名不同目录不算受保护");
    }
}
