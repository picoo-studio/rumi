use arboard::Clipboard;

pub(super) fn read() -> Result<String, String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    clipboard
        .get_text()
        .map_err(|e| format!("剪贴板没有可粘贴的文字: {e}"))
}
