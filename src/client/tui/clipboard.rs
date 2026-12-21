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
pub(super) fn dir(data: &Path) -> PathBuf {
    data.join("cache/clipboard")
}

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
        file.write_all(png)
            .and_then(|()| file.flush())
            .map_err(|e| format!("截图写入失败: {e}"))?;
        return Ok(path);
    }
    Err("截图临时文件已排满，先清理旧文件".into())
}

/// 剪贴板此刻有没有文字类型。有文字时 Terminal 自己会处理 Cmd+V（走 Event::Paste），
/// 本机按键自检必须让开，否则一次 Cmd+V 粘两遍。
pub(super) fn has_text() -> bool {
    Clipboard::new()
        .ok()
        .and_then(|mut clipboard| clipboard.get_text().ok())
        .is_some()
}

pub(super) fn read() -> Result<Content, String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    if let Ok(text) = clipboard.get_text() {
        return Ok(Content::Text(text));
    }
    let image = clipboard
        .get_image()
        .map_err(|_| "剪贴板没有可粘贴的文字或图片".to_string())?;
    encode_png(&image).map(Content::Png)
}

/// arboard 交出来的是紧密排列的 RGBA8，这里写成最小的合法 PNG：
/// 每行前补一个 filter 0 字节，IDAT 用 zlib 压缩，块校验按 PNG 规范。
pub(super) fn encode_png(image: &arboard::ImageData<'_>) -> Result<Vec<u8>, String> {
    let (width, height) = (image.width, image.height);
    let row = width * 4;
    if width == 0 || height == 0 || image.bytes.len() < row * height {
        return Err("图片没有可粘贴的像素".into());
    }
    let mut raw = Vec::with_capacity((row + 1) * height);
    for line in image.bytes.chunks_exact(row).take(height) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&raw)
        .map_err(|e| format!("图片压缩失败: {e}"))?;
    let idat = zlib.finish().map_err(|e| format!("图片压缩失败: {e}"))?;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &idat);
    push_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let mut crc = flate2::Crc::new();
    crc.update(kind);
    crc.update(body);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn clipboard_image_becomes_a_png_the_protocol_accepts() {
        let pixels: Vec<u8> = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let image = arboard::ImageData {
            width: 2,
            height: 1,
            bytes: Cow::Borrowed(&pixels),
        };
        let png = encode_png(&image).unwrap();
        let attached = rumi_core::protocol::Image::from_png(&png).unwrap();
        rumi_core::protocol::validate_images(&[attached]).unwrap();
        assert_eq!(inflate_idat(&png), vec![0, 255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn repeated_screenshots_take_the_next_free_number() {
        let dir = std::env::temp_dir().join(format!("rumi-clip-{}-1", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save(&dir, b"one").unwrap();
        let second = save(&dir, b"two").unwrap();
        assert_eq!(first.file_name().unwrap(), "clipboard-1.png");
        assert_eq!(second.file_name().unwrap(), "clipboard-2.png");
        // 不覆盖：后一张写的是新编号，前一张内容原样在。
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_pixels_are_rejected() {
        let image = arboard::ImageData {
            width: 2,
            height: 1,
            bytes: Cow::Borrowed(&[0, 0, 0]),
        };
        assert!(encode_png(&image).is_err());
    }

    /// IDAT 解压出来就是「filter 0 + 原始 RGBA」的逐行字节，用来核对编码没有偏一列。
    fn inflate_idat(png: &[u8]) -> Vec<u8> {
        let body = chunk(png, b"IDAT");
        let mut out = Vec::new();
        std::io::copy(&mut flate2::read::ZlibDecoder::new(body), &mut out).unwrap();
        out
    }

    fn chunk<'a>(png: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        let mut rest = &png[8..];
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            if &rest[4..8] == kind {
                return &rest[8..8 + len];
            }
            rest = &rest[12 + len..];
        }
        panic!("PNG 里没有 {} 块", String::from_utf8_lossy(kind));
    }
}
