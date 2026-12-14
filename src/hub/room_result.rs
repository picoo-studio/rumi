use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use rumi_core::protocol::{nid, ResultPage};

use crate::result_page::{invalid_offset, text_page, PAGE_BYTES};

pub(super) const INLINE_BYTES: usize = 24 * 1024;
const PREVIEW_CHARS: usize = 600;
const DIR: &str = "log/room-results";

pub(super) fn for_chat(data: &Path, text: &str) -> io::Result<Option<String>> {
    for_chat_parts(data, &[text])
}

pub(super) fn for_query(data: &Path, label: &str, body: &str) -> io::Result<String> {
    let parts = [label, "\n", body];
    Ok(for_chat_parts(data, &parts)?.unwrap_or_else(|| parts.concat()))
}

fn for_chat_parts(data: &Path, parts: &[&str]) -> io::Result<Option<String>> {
    let len = parts.iter().map(|part| part.len()).sum::<usize>();
    if len <= INLINE_BYTES {
        return Ok(None);
    }
    let id = save_parts(data, parts)?;
    let mut chars = parts.iter().flat_map(|part| part.chars());
    let mut preview: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.pop();
        preview.push('…');
    }
    Ok(Some(format!(
        "完整回复已保存（{len} 字节）。在终端运行 `rumi result {id}` 读取全文。\n\n预览：\n{preview}",
    )))
}

pub(super) fn save(data: &Path, text: &str) -> io::Result<String> {
    save_parts(data, &[text])
}

fn save_parts(data: &Path, parts: &[&str]) -> io::Result<String> {
    let id = nid();
    let dir = data.join(DIR);
    std::fs::create_dir_all(&dir)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let path = dir.join(&id);
    let mut file = options.open(&path)?;
    if let Err(error) = parts
        .iter()
        .try_for_each(|part| file.write_all(part.as_bytes()))
        .and_then(|_| file.sync_all())
    {
        if let Err(cleanup) = std::fs::remove_file(&path) {
            crate::log_err(data, &format!("清理未写完的房间回执失败：{cleanup}"));
        }
        return Err(error);
    }
    Ok(id)
}

pub(super) fn read(data: &Path, id: &str, offset: u64) -> Result<ResultPage, String> {
    if !id.split_once('-').is_some_and(|(a, b)| {
        [a, b]
            .into_iter()
            .all(|s| !s.is_empty() && s.len() <= 16 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    }) {
        return Err("房间回执 ID 无效".into());
    }
    read_file(&data.join(DIR).join(id), offset)
}

fn read_file(path: &Path, offset: u64) -> Result<ResultPage, String> {
    let io_error = |error| format!("读取房间回执失败：{error}");
    let mut file = File::open(path).map_err(io_error)?;
    let len = file.metadata().map_err(io_error)?.len();
    if offset > len {
        return Err(invalid_offset());
    }
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    let mut bytes = vec![0; (len - offset).min((PAGE_BYTES + 4) as u64) as usize];
    file.read_exact(&mut bytes).map_err(io_error)?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && offset + (bytes.len() as u64) < len => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| invalid_offset())?
        }
        Err(_) => return Err(invalid_offset()),
    };
    let mut page = text_page(text, 0)?;
    page.next_offset = page.next_offset.map(|next| offset + next);
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_receipt_counts_the_separator_and_previews_across_parts() {
        let data = std::env::temp_dir().join(format!("rumi-room-query-{}", nid()));
        let label = "标".repeat(596);
        let mut body = "界面".to_owned();
        body.push_str(&"x".repeat(INLINE_BYTES - label.len() - 1 - body.len()));
        assert_eq!(
            for_query(&data, &label, &body).unwrap(),
            format!("{label}\n{body}")
        );
        assert!(!data.exists());

        body.push('x');
        let display = for_query(&data, &label, &body).unwrap();
        let path = std::fs::read_dir(data.join(DIR))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(display.contains(&format!("（{} 字节）", INLINE_BYTES + 1)));
        assert!(display.ends_with(&format!("\n\n预览：\n{label}\n界面…")));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("{label}\n{body}")
        );
        std::fs::remove_dir_all(data).unwrap();
    }
}
