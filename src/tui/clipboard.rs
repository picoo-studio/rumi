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

/// 把一张 PNG 写成递增编号的临时文件，永不复盖已有文件；同一内容（重复贴图）直接复用已有文件名。
pub(super) fn save(dir: &Path, png: &[u8]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("截图目录建不了: {e}"))?;
    // 同内容已在目录里 → 复用旧文件，不每次贴同张图都新增一个文件。
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name.starts_with("clipboard-") && name.ends_with(".png")) { continue; }
            if entry.metadata().map(|m| m.len()).unwrap_or(0) as usize == png.len()
                && std::fs::read(&path).is_ok_and(|b| b == png)
            {
                return Ok(path);
            }
        }
    }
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
pub(crate) fn has_text() -> bool { Clipboard::new().ok().and_then(|mut c| c.get_text().ok()).is_some() }

/// 写文字到剪贴板：正在看会话的是远端（SMC）就一次性 ssh 过去 `pbcopy`（文字走 stdin），否则写本机 arboard。
pub(super) fn write(text: &str) -> Result<(), String> {
    if client_is_remote()
        && let Some(target) = crate::config::remote_target()
    {
        let mut child = std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "-o", "ControlMaster=auto", "-o", "ControlPath=%d/.ssh/cm-%r-%h-%p", "-o", "ControlPersist=300"])
            .arg(target)
            .arg("pbcopy")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("ssh 启动失败：{e}"))?;
        if let Some(mut stdin) = child.stdin.take() { let _ = stdin.write_all(text.as_bytes()); }
        let status = child.wait().map_err(|e| format!("等 ssh 退出失败：{e}"))?;
        return if status.success() { Ok(()) } else { Err(format!("远端写剪贴板失败：{status}")) };
    }
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    clipboard.set_text(text.to_string()).map_err(|e| format!("写剪贴板失败: {e}"))
}

/// 当前最活跃的 tmux client 来自 SSH（SMC 这类另一台机器）→ 剪贴板/链接得去那台机器上读。
/// 只看“正在看这个会话”的 client（activity 最新那个），不看 rumi 自己是怎么启动的。
pub(crate) fn client_is_remote() -> bool {
    let session = std::env::var("RUMI_SESSION").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| crate::session::DEFAULT_SESSION.to_string());
    let Some(tmux) = crate::session::tmux_bin() else { return false };
    let mut cmd = std::process::Command::new(tmux);
    if let Some(dir) = crate::session::socket_dir() { cmd.env("TMUX_TMPDIR", dir); }
    let Ok(out) = cmd.args(["list-clients", "-t", &session, "-F", "#{client_activity} #{client_pid}"]).output() else { return false };
    let mut best: Option<(u64, u32)> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(act), Some(pid)) = (it.next().and_then(|s| s.parse::<u64>().ok()), it.next().and_then(|s| s.parse::<u32>().ok())) else { continue };
        if best.is_none_or(|(a, _)| act >= a) { best = Some((act, pid)); }
    }
    let Some((_, pid)) = best else { return false };
    let Ok(ps) = std::process::Command::new("ps").args(["eww", "-p", &pid.to_string(), "-o", "command="]).output() else { return false };
    String::from_utf8_lossy(&ps.stdout).split_whitespace().any(|tok| tok.starts_with("SSH_CLIENT=") && tok.len() > "SSH_CLIENT=".len())
}

/// 远端剪贴板：一次性 ssh 过去用 JXA 读 NSPasteboard，`P<base64>`（PNG）或 `T<base64>`（文本）走 stdout 回来。
/// 同样读法 AppleScript `the clipboard as «class PNGf»` 要 ~1s（JXA 直调 AppKit 约 0.1s），而且不用常驻进程。
/// 文本也读远端：Cmd+V 映射成 Ctrl+V 后文本粘贴也走这里，不能回退到读本机剪贴板。
const REMOTE_CLIP_JS: &str = r#"ObjC.import("AppKit");var pb=$.NSPasteboard.generalPasteboard;var d=pb.dataForType("public.png");var out;if(!d.isNil()){out="P"+ObjC.unwrap(d.base64EncodedStringWithOptions(0))}else{var s=pb.stringForType("public.utf8-plain-text");if(s.isNil()){throw new Error("empty")}out="T"+ObjC.unwrap(s.dataUsingEncoding($.NSUTF8StringEncoding).base64EncodedStringWithOptions(0))}out"#;

fn read_remote() -> Option<Content> {
    if !client_is_remote() { return None; }
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "-o", "ControlMaster=auto", "-o", "ControlPath=%d/.ssh/cm-%r-%h-%p", "-o", "ControlPersist=300"])
        .arg(crate::config::remote_target()?)
        .arg(format!("osascript -l JavaScript -e '{REMOTE_CLIP_JS}'"))
        .output().ok()?;
    if !out.status.success() { return None; }
    parse_remote_payload(&String::from_utf8_lossy(&out.stdout))
}

/// 拆远端回传：`P<base64>`（PNG）或 `T<base64>`（文本）。
fn parse_remote_payload(text: &str) -> Option<Content> {
    let payload = text.trim();
    let mut chars = payload.chars();
    let kind = chars.next()?;
    let body = chars.as_str();
    match kind {
        'P' => b64_decode(body).filter(|png| png.starts_with(b"\x89PNG\r\n\x1a\n")).map(Content::Png),
        'T' => b64_decode(body).and_then(|bytes| String::from_utf8(bytes).ok()).map(Content::Text),
        _ => None,
    }
}

/// 标准 base64 解码（远端回传用，不引依赖）。
fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut buf, mut bits) = (Vec::with_capacity(text.len() * 3 / 4), 0u32, 0u32);
    for b in text.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if b == b'=' { break; }
        let v = match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'+' => 62, b'/' => 63, _ => return None } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 { bits -= 8; out.push((buf >> bits) as u8); }
    }
    Some(out)
}

pub(super) fn read() -> Result<Content, String> {
    if let Some(content) = read_remote() { return Ok(content); }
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
    fn parses_remote_payload_kind_prefix() {
        assert!(matches!(parse_remote_payload("T aGVsbG8=\n"), Some(Content::Text(t)) if t == "hello"), "文本带换行也能到");
        assert!(matches!(parse_remote_payload("PiVBORw0KGgo="), Some(Content::Png(_))), "PNG 魔数对才收");
        assert!(parse_remote_payload("P aGVsbG8=").is_none(), "P 后面不是 PNG 不接");
        assert!(parse_remote_payload("").is_none());
    }

    #[test]
    fn save_reuses_existing_file_for_same_png() {
        let dir = std::env::temp_dir().join(format!("rumi-clip-dedupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save(&dir, b"same-png-bytes").unwrap();
        let again = save(&dir, b"same-png-bytes").unwrap();
        assert_eq!(first, again, "同一张图重复粘贴应复用同一个文件");
        let other = save(&dir, b"another").unwrap();
        assert_ne!(first, other, "不同内容仍然新建文件");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "目录里只有两个文件");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn decodes_base64_with_padding() {
        assert_eq!(b64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64_decode("aGVs\nbG8=").unwrap(), b"hello", "远端回传带换行也要吃");
        assert_eq!(b64_decode("").unwrap(), b"");
        assert!(b64_decode("aGVsbG8*").is_none(), "非法字符不接");
    }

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
