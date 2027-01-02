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

/// 对话内选项链接：助手写 `[选项文字](rumi-choice)`，链接文字就是点一下要发回给模型的那句话。
/// 渲染后的目标存成 `rumi-choice:<选项文字>`，与网页/本地文档目标走同一条折行与命中链路。
const CHOICE_SCHEME: &str = "rumi-choice";
const CHOICE_PREFIX: &str = "rumi-choice:";

pub(super) fn is_choice_dest(dest: &str) -> bool {
    dest == CHOICE_SCHEME || dest == CHOICE_PREFIX
}

pub(super) fn choice_url(label: &str) -> Arc<str> { Arc::from(format!("{CHOICE_PREFIX}{label}")) }

pub(super) fn choice_payload(url: &str) -> Option<&str> {
    let label = url.strip_prefix(CHOICE_PREFIX)?;
    (!label.is_empty()).then_some(label)
}

/// 认识后缀的本地图片：不走详情面板，点开交给预览.app。
pub(super) fn is_image_path(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "heic")
    })
}

/// 图片交给系统「预览」打开（macOS）；其它平台不做事。
pub(super) fn open_in_preview(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-a").arg("Preview").arg(path)
            .stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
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

/// 在“正在看这个会话的设备”上打开链接：当前活跃 tmux client 来自 SSH（SMC 这类）就 ssh 过去 `open`
/// （URL 走 stdin 不拼串）；回连目标按该 client 的 SSH 来源地址在 `~/.ssh/config` 里取同地址的 `Host` 别名。
/// 返回 true = 远端已接走，不必再由本机浏览器打开。
async fn remote_open(url: &str) -> bool {
    let Some(target) = super::clipboard::remote_target() else { return false };
    let mut child = match tokio::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "-o", "ControlMaster=auto", "-o", "ControlPath=%d/.ssh/cm-%r-%h-%p", "-o", "ControlPersist=300"])
        .arg(target)
        .arg("u=$(cat); open \"$u\"")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(url.as_bytes()).await;
    }
    child.wait().await.is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_url_keeps_only_http_targets() {
        assert_eq!(web_url("https://a.test/x"), Some("https://a.test/x"));
        assert_eq!(web_url("file:///etc/passwd"), None);
        assert_eq!(web_url("https://a.test/with space"), None);
    }

    #[test]
    fn local_images_are_recognised_by_suffix() {
        assert!(is_image_path(std::path::Path::new("/a/b/clipboard-51.png")));
        assert!(is_image_path(std::path::Path::new("/a/b/Shot.PNG")), "大小写都认");
        assert!(!is_image_path(std::path::Path::new("/a/b/notes.md")));
        assert!(!is_image_path(std::path::Path::new("/a/b/rumi")));
    }
}
