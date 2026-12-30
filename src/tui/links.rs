//! Web link metadata travels with text through wrapping and viewport clipping.

use std::process::Stdio;
use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

pub(super) fn web_url(url: &str) -> Option<&str> {
    let authority = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    (!authority.starts_with(['/', '?', '#']) && !authority.is_empty() && !url.chars().any(|c| c.is_whitespace() || c.is_control())).then_some(url)
}

#[derive(Clone)]
pub(super) struct LinkSpan {
    pub span: Span<'static>,
    pub url: Option<Arc<str>>,
    /// 不可内部拆行（行内代码）：放得下一行时整块移到下一行，不拦腰切断。
    pub keep: bool,
}

impl std::ops::Deref for LinkSpan {
    type Target = Span<'static>;

    fn deref(&self) -> &Self::Target {
        &self.span
    }
}

impl std::ops::DerefMut for LinkSpan {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.span
    }
}

impl LinkSpan {
    pub fn raw(text: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self::styled(text, Style::default())
    }

    pub fn styled(text: impl Into<std::borrow::Cow<'static, str>>, style: Style) -> Self {
        Self { span: Span::styled(text, style), url: None, keep: false }
    }

    pub fn web(mut self, url: Option<Arc<str>>) -> Self {
        self.url = url;
        self
    }

    /// 标记为行内代码：折行时整块保留。
    pub fn keep(mut self) -> Self {
        self.keep = true;
        self
    }
}

#[derive(Clone, Default)]
pub(super) struct RenderLine {
    pub line: Line<'static>,
    pub web: Vec<(u16, u16, Arc<str>)>,
    /// 软折行的延续行：鼠标复制时接在上一行后面，不插换行。
    pub wrapped: bool,
}

impl From<Line<'static>> for RenderLine {
    fn from(line: Line<'static>) -> Self {
        Self { line, web: Vec::new(), wrapped: false }
    }
}

impl RenderLine {
    pub fn linked(spans: Vec<LinkSpan>) -> Self {
        let mut col = 0u16;
        let mut web = Vec::new();
        let spans = spans
            .into_iter()
            .map(|s| {
                let start = col;
                col = col.saturating_add(s.span.width() as u16);
                if let Some(url) = s.url.filter(|_| col > start) {
                    web.push((start, col, url));
                }
                s.span
            })
            .collect::<Vec<_>>();
        Self { line: Line::from(spans), web, wrapped: false }
    }

    /// 每行前面插一个带样式的前缀；列偏移按显示宽度算（`│ ` 是 3 字节 2 列）。
    pub fn indent_span(mut self, prefix: Span<'static>) -> Self {
        if !self.line.spans.is_empty() {
            let w = UnicodeWidthStr::width(prefix.content.as_ref()) as u16;
            self.line.spans.insert(0, prefix);
            for (start, end, _) in &mut self.web {
                *start += w;
                *end += w;
            }
        }
        self
    }
}

pub(super) async fn open_web(url: Arc<str>) -> Result<(), String> {
    let url = web_url(&url).ok_or("仅支持 HTTP/HTTPS 链接")?;
    if remote_open(url).await { return Ok(()); }
    let opener = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
    let status = tokio::process::Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|err| err.to_string())?;
    if status.success() { Ok(()) } else { Err(status.to_string()) }
}

/// 在“正在看这个会话的设备”上打开链接：`RUMI_REMOTE_OPEN_CMD`（默认 `~/.rumi/bin/remote-open.sh`）
/// 自己判断当前活跃 tmux client 是不是来自 SSH（SMC 这类客户端），是就在那台机器上 `open` 并返回 0。
/// 返回 true 表示远端已接走，不必再由本机浏览器打开。
async fn remote_open(url: &str) -> bool {
    match remote_open_cmd() {
        Some(cmd) => run_hook(&cmd, url).await,
        None => false,
    }
}

/// 远端打开钩子：`RUMI_REMOTE_OPEN_CMD` 优先，其次数据目录下的 `bin/remote-open.sh`（装了才用）。
fn remote_open_cmd() -> Option<String> {
    if let Some(cmd) = std::env::var("RUMI_REMOTE_OPEN_CMD").ok().filter(|s| !s.trim().is_empty()) { return Some(cmd); }
    let hook = crate::data_dir()?.join("bin/remote-open.sh");
    hook.is_file().then(|| hook.display().to_string())
}

/// 跑钩子：链接作为最后一个参数传给钩子程序（不经 shell，链接里的 `? & %` 不会被二次解释）；退出码 0 = 远端已打开。
async fn run_hook(cmd: &str, url: &str) -> bool {
    let mut parts = cmd.split_whitespace();
    let Some(prog) = parts.next() else { return false };
    tokio::process::Command::new(prog)
        .args(parts)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时钩子脚本：把收到的 `$1` 写到文件里，按给定退出码结束。
    fn hook(name: &str, exit_code: i32) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("rumi-remote-open-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (script, seen) = (dir.join("hook.sh"), dir.join("arg"));
        std::fs::write(&script, format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nexit {exit_code}\n", seen.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, seen)
    }

    #[tokio::test]
    async fn remote_open_hands_the_url_to_the_hook_as_argv1() {
        let (script, seen) = hook("ok", 0);
        assert!(run_hook(&script.display().to_string(), "https://a.test/x?y=1&z=2").await, "钩子退出 0 = 远端已打开");
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "https://a.test/x?y=1&z=2", "链接整串作为末尾参数进钩子，不被 shell 二次拆词");
        let _ = std::fs::remove_dir_all(script.parent().unwrap());
    }

    #[tokio::test]
    async fn remote_open_falls_back_to_local_browser_when_hook_declines() {
        let (script, _seen) = hook("no", 1);
        assert!(!run_hook(&script.display().to_string(), "https://a.test/").await, "钩子退出非 0（客户端在本机 / ssh 失败）= 本地浏览器打开");
        let _ = std::fs::remove_dir_all(script.parent().unwrap());
    }

    #[test]
    fn web_url_keeps_only_http_targets() {
        assert_eq!(web_url("https://a.test/x"), Some("https://a.test/x"));
        assert_eq!(web_url("file:///etc/passwd"), None);
        assert_eq!(web_url("https://a.test/with space"), None);
    }
}
