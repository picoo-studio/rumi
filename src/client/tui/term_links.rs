//! 终端外部链接：点击 http/https 网址交给系统默认浏览器。
//!
//! 只接受明确的 http(s) 地址；拒绝带账号密码、控制字符或其他 scheme 的输入，
//! 不把用户输入交给 shell 解释。启动失败时把具体原因交回 TUI toast，便于排查。

use std::process::{Command, Stdio};

fn validated_url(raw: &str) -> Result<&str, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("链接为空，未打开浏览器".into());
    }
    if value.chars().any(char::is_control) {
        return Err("链接含无效控制字符，未打开浏览器".into());
    }
    let parsed = url::Url::parse(value)
        .map_err(|_| format!("不是可打开的网址：{value}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("只打开 http/https 网址：{value}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("链接包含账号信息，未自动打开".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("网址缺少主机：{value}"));
    }
    Ok(value)
}

/// 调用系统默认浏览器打开外部网址；测试可注入启动器以核对校验与调用。
pub(super) fn open_in_browser(url: &str) -> Result<(), String> {
    open_in_browser_with(url, open_system_link_platform)
}

fn open_in_browser_with(
    url: &str,
    spawn: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    let value = validated_url(url)?;
    spawn(value)
}

fn spawn_detached(program: &str, args: &[&str]) -> Result<(), String> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("打开链接失败（{program}）：{error}"))
}

#[cfg(windows)]
fn open_system_link_platform(value: &str) -> Result<(), String> {
    // rundll32 直接接收 URL 参数，不经 cmd.exe 解释 & 等特殊字符。
    spawn_detached("rundll32", &["url.dll,FileProtocolHandler", value])
}

#[cfg(target_os = "macos")]
fn open_system_link_platform(value: &str) -> Result<(), String> {
    spawn_detached("open", &[value])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_system_link_platform(value: &str) -> Result<(), String> {
    spawn_detached("xdg-open", &[value])
}

#[cfg(not(any(unix, windows)))]
fn open_system_link_platform(_value: &str) -> Result<(), String> {
    Err("当前系统不支持自动打开浏览器，请复制链接手动打开".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_http_links_reach_the_browser_launcher() {
        for url in [
            "https://aide.maxiot.com/path?x=1&y=2",
            "http://127.0.0.1:8787/health",
            "  https://example.com/a  ",
        ] {
            let mut opened = None;
            let result = open_in_browser_with(url, |value| {
                opened = Some(value.to_string());
                Ok(())
            });
            assert_eq!(result, Ok(()), "{url}");
            assert_eq!(opened.as_deref(), Some(url.trim()));
        }
        for url in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "mailto:user@example.com",
            "https://user:secret@example.com/path",
            "https://example.com/\nnext",
            "not a url",
        ] {
            let mut called = false;
            let result = open_in_browser_with(url, |_| {
                called = true;
                Ok(())
            });
            assert!(result.is_err(), "should reject {url:?}");
            assert!(!called, "unsafe URL reached launcher: {url:?}");
        }
    }

    #[test]
    fn launcher_spawn_error_is_reported_without_panicking() {
        let result = open_in_browser_with("https://example.com", |_| {
            Err("打开链接失败（open）：not found".into())
        });
        assert_eq!(result, Err("打开链接失败（open）：not found".into()));
    }
}
