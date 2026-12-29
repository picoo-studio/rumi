//! 系统剪贴板读取：文字按文本粘贴，剪贴板里只有图时按 PNG 粘贴。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use arboard::Clipboard;

/// 一次粘贴拿到的东西。有可用文字就先粘文字，截图这类只有图的走图片。
pub(super) enum Content {
    Text(String),
    /// 剪贴板里的图已编成 PNG：落临时文件后以路径占位进输入框。
    Png(Vec<u8>),
}

/// 粘贴截图的临时文件目录：数据目录下的 `cache/clipboard`（默认 `~/.rumi/cache/clipboard`）。
pub(super) fn dir(data: &Path) -> PathBuf { data.join("cache/clipboard") }

/// 把一张 PNG 写成递增编号的临时文件，永不覆盖已有文件。
pub(super) fn save(dir: &Path, png: &[u8]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("截图目录建不了: {e}"))?;
    for n in 1..=9999u32 {
        let path = dir.join(format!("clipboard-{n}.png"));
        // create_new：已被占用的编号直接跳过，不覆盖别人手里的截图。
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("截图存不了: {e}")),
        };
        file.write_all(png).and_then(|()| file.flush()).map_err(|e| format!("截图写入失败: {e}"))?;
        return Ok(path);
    }
    Err("截图临时文件已排满，先清理旧文件".into())
}

/// 剪贴板此刻有没有文字类型（有则让 Terminal 自己走 Event::Paste，避免粘两遍）。
pub(super) fn has_text() -> bool { Clipboard::new().ok().and_then(|mut c| c.get_text().ok()).is_some() }

/// 写文字到系统剪贴板（`/copy` 用）。
pub(super) fn write(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    clipboard.set_text(text.to_string()).map_err(|e| format!("写剪贴板失败: {e}"))
}

fn read_remote_png() -> Option<Vec<u8>> {
    let cmd = std::env::var("RUMI_CLIPBOARD_PNG_CMD").ok().filter(|s| !s.is_empty())?;
    let out = std::process::Command::new("sh").args(["-c", &cmd]).output().ok()?;
    (out.status.success() && out.stdout.starts_with(b"\x89PNG\r\n\x1a\n")).then_some(out.stdout)
}

pub(super) fn read() -> Result<Content, String> {
    if let Some(png) = read_remote_png() { return Ok(Content::Png(png)); }
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    if let Ok(text) = clipboard.get_text() { return Ok(Content::Text(text)); }
    let image = clipboard.get_image().map_err(|_| "剪贴板没有可粘贴的文字或图片".to_string())?;
    encode_png(&image).map(Content::Png)
}

/// arboard RGBA8 → 最小合法 PNG（每行 filter 0 + zlib IDAT + CRC）。
pub(super) fn encode_png(image: &arboard::ImageData<'_>) -> Result<Vec<u8>, String> {
    let (width, height) = (image.width, image.height);
    let row = width * 4;
    if width == 0 || height == 0 || image.bytes.len() < row * height {
        return Err("图片没有可粘贴的像素".into());
    }
    let mut raw = Vec::with_capacity((row + 1) * height);
    for line in image.bytes.chunks_exact(row).take(height) { raw.push(0); raw.extend_from_slice(line); }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&raw).map_err(|e| format!("图片压缩失败: {e}"))?;
    let idat = zlib.finish().map_err(|e| format!("图片压缩失败: {e}"))?;
    let (mut png, mut ihdr) = (b"\x89PNG\r\n\x1a\n".to_vec(), Vec::with_capacity(13));
    ihdr.extend_from_slice(&(width as u32).to_be_bytes()); ihdr.extend_from_slice(&(height as u32).to_be_bytes()); ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut png, b"IHDR", &ihdr); push_chunk(&mut png, b"IDAT", &idat); push_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes()); out.extend_from_slice(kind); out.extend_from_slice(body);
    let mut crc = flate2::Crc::new(); crc.update(kind); crc.update(body); out.extend_from_slice(&crc.sum().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use super::*;

    #[test]
    fn encodes_png_rejects_empty_and_numbers_saves() {
        let image = arboard::ImageData { width: 2, height: 1, bytes: Cow::Borrowed(&[255, 0, 0, 255, 0, 255, 0, 255]) };
        let png = encode_png(&image).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let mut rest = &png[8..];
        let mut out = Vec::new();
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            if &rest[4..8] == b"IDAT" {
                std::io::copy(&mut flate2::read::ZlibDecoder::new(&rest[8..8 + len]), &mut out).unwrap();
            }
            rest = &rest[12 + len..];
        }
        assert_eq!(out, vec![0, 255, 0, 0, 255, 0, 255, 0, 255]);
        assert!(encode_png(&arboard::ImageData { width: 2, height: 1, bytes: Cow::Borrowed(&[0, 0, 0]) }).is_err());

        let dir = std::env::temp_dir().join(format!("rumi-clip-{}-1", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save(&dir, b"one").unwrap();
        let second = save(&dir, b"two").unwrap();
        assert_eq!((first.file_name().unwrap(), second.file_name().unwrap()), ("clipboard-1.png".as_ref(), "clipboard-2.png".as_ref()));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
