//! 系统剪贴板读取：文字按文本粘贴，剪贴板里只有图时按图片附件粘贴。

use std::io::Write;

use arboard::Clipboard;
use rumi_core::protocol::Image;

/// 一次粘贴拿到的东西。有可用文字就先粘文字，截图这类只有图的走图片。
pub(super) enum Content {
    Text(String),
    Image(Image),
}

pub(super) fn read() -> Result<Content, String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    if let Ok(text) = clipboard.get_text() {
        return Ok(Content::Text(text));
    }
    let image = clipboard
        .get_image()
        .map_err(|_| "剪贴板没有可粘贴的文字或图片".to_string())?;
    let png = encode_png(&image)?;
    Image::from_png(&png).map(Content::Image)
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
        let attached = Image::from_png(&png).unwrap();
        rumi_core::protocol::validate_images(&[attached]).unwrap();
        assert_eq!(inflate_idat(&png), vec![0, 255, 0, 0, 255, 0, 255, 0, 255]);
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
