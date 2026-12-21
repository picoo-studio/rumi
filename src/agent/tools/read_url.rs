//! `read` 的 URL 输入：`file://` 与 `http(s)://`。
//!
//! 本地路径的根目录边界在 `select_root_for_path_arg`；URL 不经它 ——
//! `file://` 读本机路径（与 shell 能读的范围一致），`http(s)://` 直接下载。
//! 判断按内容而不按下标命名：图片按图片返回（上限同 `rig_tools::attach`），
//! 其余按文本给行，offset/limit 照用。

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use rig_core::message::{ImageMediaType, ToolResultContent};
use rig_core::tool::{ToolExecutionError, ToolOutput};
use rig_tools::ReadArgs;

/// 一张图片的字节上限，与 `rig_tools::attach` 给模型的图片同额（5 MB 的 3/4）。
const IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024 / 4 * 3;
/// 文本源与本地 `read` 同一上限。
const TEXT_MAX_BYTES: u64 = rig_tools::MAX_FILE_BYTES;
const TIMEOUT: Duration = Duration::from_secs(20);

/// `args.path` 是不是本模块接的 URL。只认这三种 scheme，别的交给原 read 报错。
pub(crate) fn url_arg(args: &serde_json::Value) -> Option<&str> {
    let path = args.get("path")?.as_str()?.trim();
    let lower = path.to_ascii_lowercase();
    ["http://", "https://", "file://"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
        .then_some(path)
}

/// 读一个 URL：图片给图片，其余按文本给行。
pub(crate) async fn read(
    args: &serde_json::Value,
    url: &str,
) -> Result<ToolOutput, ToolExecutionError> {
    let parsed = url::Url::parse(url)
        .map_err(|error| ToolExecutionError::invalid_args(format!("{url} 不是合法 URL：{error}")))?;
    let bytes = match parsed.scheme() {
        "file" => file_bytes(&parsed)?,
        "http" | "https" => fetch(&parsed).await?,
        _ => {
            return Err(ToolExecutionError::invalid_args(format!(
                "{url}：read 只接 file:// 与 http(s):// URL"
            )))
        }
    };
    if let Some(media_type) = ImageMediaType::sniff(&bytes) {
        return image_output(url, &bytes, media_type);
    }
    text_output(args, url, bytes)
}

fn file_bytes(url: &url::Url) -> Result<Vec<u8>, ToolExecutionError> {
    let path = file_path(url)?;
    let meta = std::fs::metadata(&path)
        .map_err(|error| ToolExecutionError::other(format!("{url}: {error}")))?;
    if meta.is_dir() {
        return Err(ToolExecutionError::other(format!("{url}: 是目录，不是文件")));
    }
    if meta.len() > TEXT_MAX_BYTES {
        return Err(too_large(url, meta.len()));
    }
    std::fs::read(&path).map_err(|error| ToolExecutionError::other(format!("{url}: {error}")))
}

/// `file://` 只接本机绝对路径（`file:///tmp/a.png`）；带别的主机名不换算。
fn file_path(url: &url::Url) -> Result<PathBuf, ToolExecutionError> {
    if !url.path().starts_with('/') {
        return Err(ToolExecutionError::invalid_args(format!(
            "{url}：file:// 后要写本机绝对路径，例如 file:///tmp/shot.png"
        )));
    }
    url.to_file_path().map_err(|_| {
        ToolExecutionError::invalid_args(format!("{url} 不是本机文件 URL（主机名只认空或 localhost）"))
    })
}

async fn fetch(url: &url::Url) -> Result<Vec<u8>, ToolExecutionError> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| ToolExecutionError::other(format!("{url}: {error}")))?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| ToolExecutionError::other(format!("{url}: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(ToolExecutionError::other(format!("{url}: HTTP {status}")));
    }
    if let Some(length) = response.content_length() {
        if length > TEXT_MAX_BYTES {
            return Err(too_large(url, length));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ToolExecutionError::other(format!("{url}: {error}")))?
    {
        if bytes.len() as u64 + chunk.len() as u64 > TEXT_MAX_BYTES {
            return Err(too_large(url, bytes.len() as u64 + chunk.len() as u64));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn too_large(url: &url::Url, length: u64) -> ToolExecutionError {
    ToolExecutionError::other(format!(
        "{url}: 有 {} KB，超过 read 的上限 {} KB",
        length.div_ceil(1024),
        TEXT_MAX_BYTES / 1024
    ))
}

fn image_output(
    url: &str,
    bytes: &[u8],
    media_type: ImageMediaType,
) -> Result<ToolOutput, ToolExecutionError> {
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(ToolExecutionError::other(format!(
            "{url}: 图片有 {} KB，超过给图片的上限 {} KB",
            bytes.len().div_ceil(1024),
            IMAGE_MAX_BYTES / 1024
        )));
    }
    let base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    ToolOutput::content(vec![
        ToolResultContent::text(format!(
            "{url}: a {} image of {} KB",
            image_name(&media_type),
            bytes.len().div_ceil(1024)
        )),
        ToolResultContent::image_base64(&base64, Some(media_type), None),
    ])
}

/// 与 rig 的 `read` 读本地图片同一称呼。
fn image_name(media_type: &ImageMediaType) -> &'static str {
    match media_type {
        ImageMediaType::PNG => "PNG",
        ImageMediaType::JPEG => "JPEG",
        ImageMediaType::GIF => "GIF",
        ImageMediaType::WEBP => "WebP",
        ImageMediaType::HEIC => "HEIC",
        ImageMediaType::HEIF => "HEIF",
        ImageMediaType::SVG => "SVG",
    }
}

fn text_output(
    args: &serde_json::Value,
    url: &str,
    bytes: Vec<u8>,
) -> Result<ToolOutput, ToolExecutionError> {
    if bytes.contains(&0) {
        return Err(ToolExecutionError::other(format!(
            "{url}: 既不是 read 认得的图片，也不是文本"
        )));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Err(ToolExecutionError::other(format!(
            "{url}: 既不是 read 认得的图片，也不是 UTF-8 文本"
        )));
    };
    let read = serde_json::from_value::<ReadArgs>(args.clone()).unwrap_or_else(|_| ReadArgs::new(url));
    Ok(ToolOutput::text(read.show(&text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        // 并发跑时同一毫秒两个用例会撞在同一个目录，得带个序号。
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rumi-read-url-{}-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn url_arg_recognizes_only_url_schemes() {
        assert_eq!(url_arg(&serde_json::json!({"path": "http://127.0.0.1:9222/json"})), Some("http://127.0.0.1:9222/json"));
        assert_eq!(url_arg(&serde_json::json!({"path": " HTTPS://example.com/a.png "})), Some("HTTPS://example.com/a.png"));
        assert_eq!(url_arg(&serde_json::json!({"path": "file:///tmp/shot.png"})), Some("file:///tmp/shot.png"));
        assert_eq!(url_arg(&serde_json::json!({"path": "/tmp/shot.png"})), None);
        assert_eq!(url_arg(&serde_json::json!({"path": "docs/http://x"})), None);
        assert_eq!(url_arg(&serde_json::json!({})), None);
    }

    #[tokio::test]
    async fn file_url_reads_image_outside_any_root() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let path = temp_file("shot.png", png);
        let url = url::Url::from_file_path(&path).unwrap().to_string();
        let output = read(&serde_json::json!({"path": url.clone()}), &url).await.unwrap();
        let blocks = output.as_content();
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert!(matches!(&blocks[0], ToolResultContent::Text(text) if text.text.contains("PNG image")));
        assert!(matches!(&blocks[1], ToolResultContent::Image(_)), "{blocks:?}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn file_url_reads_text_with_offset_and_limit() {
        let path = temp_file("notes.txt", b"one\ntwo\nthree\n");
        let url = url::Url::from_file_path(&path).unwrap().to_string();
        let output = read(&serde_json::json!({"path": url.clone(), "offset": 2, "limit": 1}), &url)
            .await
            .unwrap();
        assert_eq!(output.as_text(), Some("two\n[1 more lines; read on with offset 3]\n"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn file_url_rejects_binary_and_other_hosts() {
        let bin = temp_file("blob.bin", b"\x00\x01\x02");
        let url = url::Url::from_file_path(&bin).unwrap().to_string();
        let error = read(&serde_json::json!({"path": url.clone()}), &url).await.unwrap_err();
        assert!(error.message().contains("既不是"), "{}", error.message());
        let error = read(&serde_json::json!({"path": "file://host/tmp/a.txt"}), "file://host/tmp/a.txt")
            .await
            .unwrap_err();
        assert!(error.message().contains("不是本机文件 URL"), "{}", error.message());
        let _ = std::fs::remove_dir_all(bin.parent().unwrap());
    }

    /// 在木机环回端口回一次响应，不靠外网。
    async fn serve_once(
        listener: &tokio::net::TcpListener,
        status: &str,
        content_length: usize,
        body: &'static [u8],
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await.unwrap();
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/octet-stream\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn http_url_returns_image_text_and_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let serve = tokio::spawn(async move {
            serve_once(&listener, "200 OK", png.len(), png).await;
            serve_once(&listener, "200 OK", 6, b"hello\n").await;
            serve_once(&listener, "404 Not Found", 0, b"").await;
            serve_once(&listener, "200 OK", 99_999_999, b"").await;
        });
        let image_url = format!("http://127.0.0.1:{port}/shot.png");
        let output = read(&serde_json::json!({"path": image_url.clone()}), &image_url)
            .await
            .unwrap();
        assert!(
            output
                .as_content()
                .iter()
                .any(|block| matches!(block, ToolResultContent::Image(_))),
            "{output:?}"
        );
        let text_url = format!("http://127.0.0.1:{port}/notes.txt");
        let output = read(&serde_json::json!({"path": text_url.clone()}), &text_url)
            .await
            .unwrap();
        assert_eq!(output.as_text(), Some("hello\n"));
        let not_found = read(&serde_json::json!({"path": image_url.clone()}), &image_url)
            .await
            .unwrap_err();
        assert!(not_found.message().contains("HTTP 404"), "{}", not_found.message());
        let too_big = read(&serde_json::json!({"path": image_url.clone()}), &image_url)
            .await
            .unwrap_err();
        assert!(too_big.message().contains("超过 read 的上限"), "{}", too_big.message());
        serve.await.unwrap();
    }
}
