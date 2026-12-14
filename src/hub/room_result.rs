use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use rumi_core::protocol::{nid, ResultPage};

use crate::result_page::{invalid_offset, text_page, PAGE_BYTES};

pub(super) const INLINE_BYTES: usize = 24 * 1024;
const DIR: &str = "log/room-results";

pub(super) fn for_chat(data: &Path, text: &str) -> io::Result<Option<String>> {
    if text.len() <= INLINE_BYTES {
        return Ok(None);
    }
    let id = save(data, text)?;
    Ok(Some(format!(
        "完整回复已保存（{} 字节）。在终端运行 `rumi result {id}` 读取全文。\n\n预览：\n{}",
        text.len(),
        crate::clip_head(text, 600),
    )))
}

pub(super) fn save(data: &Path, text: &str) -> io::Result<String> {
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
    if let Err(error) = file
        .write_all(text.as_bytes())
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
