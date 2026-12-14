use rumi_core::protocol::ResultPage;

pub(crate) const PAGE_BYTES: usize = 16 * 1024;

pub(crate) fn text_page(text: &str, offset: u64) -> Result<ResultPage, String> {
    let start = usize::try_from(offset).map_err(|_| invalid_offset())?;
    if !text.is_char_boundary(start) {
        return Err(invalid_offset());
    }
    let end = text.floor_char_boundary(start.saturating_add(PAGE_BYTES));
    Ok(ResultPage {
        content: text[start..end].to_owned(),
        next_offset: (end < text.len()).then_some(end as u64),
    })
}

pub(crate) fn invalid_offset() -> String {
    "续读位置无效，请使用上次返回的 next_offset".into()
}
