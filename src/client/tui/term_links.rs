//! 终端外部链接：网址交给系统浏览器、本地命令在新终端窗口打开。
//! 待决词条/说明抽屉已随确认链路删除，这里只留外部打开与屏幕链接收集。

use std::{process::Command, process::Stdio};

use ratatui::layout::Rect;

use super::UiState;

#[derive(Clone, Copy)]
struct ExternalLinkOps {
    open_command_in_terminal: fn(&str) -> Result<(), String>,
}

const EXTERNAL_LINK_OPS: ExternalLinkOps = ExternalLinkOps {
    open_command_in_terminal: open_command_new_terminal,
};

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

pub(super) fn open_task_external(ui: &mut UiState, open: &str) -> Result<(), String> {
    open_task_external_with(ui, open, &EXTERNAL_LINK_OPS)
}

fn open_task_external_with(
    ui: &mut UiState,
    open: &str,
    ops: &ExternalLinkOps,
) -> Result<(), String> {
    let value = open.trim();
    if value.is_empty() {
        return Err("外部链接为空".into());
    }
    if is_external_url(value) {
        if value.chars().any(char::is_control) {
            return Err("外部链接含无效控制字符".into());
        }
        ui.toast = "由终端打开：Cmd/Ctrl+点击标签；捕获冲突可用 RUMI_NO_MOUSE=1 rumi".into();
        return Ok(());
    }
    (ops.open_command_in_terminal)(value)?;
    ui.toast = "已在新终端窗口打开".into();
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn spawn_command(program: &str, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("启动 {program} 失败: {error}"))
}

#[cfg(target_os = "macos")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    let escaped = command.replace('\\', "\\\\").replace('\"', "\\\"");
    let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
    let args = [
        "-e",
        "tell application \"Terminal\" to activate",
        "-e",
        script.as_str(),
    ];
    // Wait for the Apple event result: spawning osascript alone hides permission failures.
    let output = Command::new("osascript")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("启动 osascript 失败: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "新终端打开失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    let candidates: &[(&str, &[&str])] = &[
        ("x-terminal-emulator", &["-e", "sh", "-lc", command]),
        ("gnome-terminal", &["--", "sh", "-lc", command]),
        ("konsole", &["-e", "sh", "-lc", command]),
        ("alacritty", &["-e", "sh", "-lc", command]),
    ];
    for (program, args) in candidates {
        if spawn_command(program, args).is_ok() {
            return Ok(());
        }
    }
    Err("未检测到可用终端".into())
}

#[cfg(target_os = "windows")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    spawn_command("cmd", &["/C", "start", "cmd", "/K", command])
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn open_command_new_terminal(_: &str) -> Result<(), String> {
    Err("当前系统不支持新开终端".into())
}

/// 本帧屏幕上的可点链接：只剩任务卡外部链接（PR/分支等），词条链接已随确认链路删除。
pub(super) fn screen_links(ui: &UiState, area: Rect) -> Vec<(Rect, String)> {
    super::tasks::screen_links(ui, area)
}
