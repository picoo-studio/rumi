use arboard::{Clipboard, ImageData};

use crate::protocol::Image;

pub(super) enum Content {
    Image(Image),
    Text(String),
}

pub(super) fn read() -> Result<Content, String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    match clipboard.get_image() {
        Ok(image) => encode_image(image).map(Content::Image),
        Err(arboard::Error::ContentNotAvailable) => clipboard
            .get_text()
            .map(Content::Text)
            .map_err(|e| format!("剪贴板没有可粘贴的图片或文字: {e}")),
        Err(e) => Err(format!("读取剪贴板图片失败: {e}")),
    }
}

fn encode_image(image: ImageData<'_>) -> Result<Image, String> {
    let width = u32::try_from(image.width).map_err(|_| "图片宽度过大")?;
    let height = u32::try_from(image.height).map_err(|_| "图片高度过大")?;
    let expected = image
        .width
        .checked_mul(image.height)
        .and_then(|n| n.checked_mul(4))
        .ok_or("图片尺寸过大")?;
    if width == 0 || height == 0 || image.bytes.len() != expected {
        return Err("剪贴板图片数据无效".into());
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("图片编码失败: {e}"))?;
        writer
            .write_image_data(&image.bytes)
            .map_err(|e| format!("图片编码失败: {e}"))?;
        writer.finish().map_err(|e| format!("图片编码失败: {e}"))?;
    }
    Image::from_png(&bytes)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn clipboard_pixels_become_png_attachment() {
        let image = encode_image(ImageData {
            width: 2,
            height: 1,
            bytes: Cow::Borrowed(&[255, 0, 0, 255, 0, 255, 0, 255]),
        })
        .unwrap();
        assert_eq!(image.mime_type, "image/png");
        crate::protocol::validate_images(&[image]).unwrap();
    }

    #[test]
    fn invalid_clipboard_pixels_are_rejected() {
        assert!(encode_image(ImageData {
            width: 2,
            height: 1,
            bytes: Cow::Borrowed(&[255, 0, 0, 255]),
        })
        .is_err());
    }
}
