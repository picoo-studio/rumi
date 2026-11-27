use rumi_core::protocol::valid_name;
use std::path::PathBuf;

pub(super) fn name_file() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUMI_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("name"));
    }
    let home = std::env::var_os("HOME")?;
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"));
    Some(base.join("rumi").join("name"))
}

pub(crate) fn saved_name() -> Option<String> {
    let text = std::fs::read_to_string(name_file()?).ok()?;
    let name = text.trim();
    valid_name(name).then(|| name.to_string())
}

pub(super) fn save_name(name: &str) {
    let Some(path) = name_file() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, name);
}
