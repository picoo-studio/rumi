//! 终端外部链接：网址交给系统浏览器。面板退役后只留外部打开。

use std::{process::Command, process::Stdio};

use ratatui::layout::Rect;

use super::UiState;

pub(super) fn is_external_url(open: &str) -> bool {
    let value = open.trim();
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with("ws://")
        || value.starts_with("wss://")
}

/// 笔记正文里的网址链接：交给系统默认浏览器打开，不拦在终端里。
pub(super) fn open_in_browser(url: &str) -> Result<(), String> {
    let value = url.trim();
    if value.is_empty() {
        return Err("链接为空".into());
    }
    if !is_external_url(value) {
        return Err(format!("不是可打开的地址：{value}"));
    }
    open_system_link(value)
}

pub(super) fn open_registered_link(value: &str) -> Result<(), String> {
    let parsed = url::Url::parse(value).map_err(|_| "不是有效的外部协议链接")?;
    if matches!(
        parsed.scheme(),
        "http" | "https" | "rumi-note" | "rumi-task" | "javascript" | "data" | "file" | "vbscript"
    ) || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("不是允许打开的外部协议链接".into());
    }
    open_system_link(value)
}

fn open_system_link(value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err("链接含无效控制字符".into());
    }
    open_system_link_platform(value)
}

#[cfg(windows)]
fn open_system_link_platform(value: &str) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let url: Vec<u16> = value.encode_utf16().chain([0]).collect();
    // Pass the URL to the registered handler without cmd.exe interpreting it.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result <= 32 {
        return Err(format!("打开链接失败：{result}"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn open_system_link_platform(value: &str) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(program)
        .arg(value)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("打开链接失败：{error}"))
}

/// 本帧屏幕上的可点链接：面板退役后不再有屏幕级外部链接。
pub(super) fn screen_links(_ui: &UiState, _area: Rect) -> Vec<(Rect, String)> {
    Vec::new()
}
