//! `/reload` 所需的本地 Hub 重载与受保护端口判断（原 update.rs 的精简残留）。

use std::path::{Path, PathBuf};

use crate::process_util::is_executable_file;

const RUMI_BIN_NAME: &str = "rumi";
const PROTECTED_HUB_PORT: u16 = 18787;

fn reload_hub_force_now(port: u16, token: &str, data: &Path) -> Result<bool, String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return tokio::task::block_in_place(|| {
            handle.block_on(crate::cli::reload_hub_force("127.0.0.1", port, token, data))
        });
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(crate::cli::reload_hub_force("127.0.0.1", port, token, data))
}

pub(crate) fn reload(
    data: &Path,
    host: &str,
    port: u16,
    token: &str,
) -> Result<(String, bool), String> {
    if !crate::cli::is_loopback(host) {
        return Err("/reload 只支持本机 hub".into());
    }
    if reload_hub_force_now(port, token, data)? {
        Ok(("hub=已重启 TUI=延后（空闲后重载）".into(), true))
    } else {
        Ok(("hub=重启请求已提交 TUI=延后（空闲后重载）".into(), true))
    }
}

pub(crate) fn path_binary() -> Option<PathBuf> {
    let entry = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(RUMI_BIN_NAME))
        .find(|path| is_executable_file(path))?;
    let resolved = std::fs::canonicalize(&entry).ok();
    resolved.or(Some(entry))
}

pub(crate) fn protected_hub(data: &Path, port: Option<u16>) -> bool {
    port == Some(PROTECTED_HUB_PORT)
        || crate::client::device::load_preferred_hub(data)
            .ok()
            .is_some_and(|hub| hub.port == Some(PROTECTED_HUB_PORT))
        || data.components().any(|part| part.as_os_str() == "18787")
        || std::fs::canonicalize(data)
            .ok()
            .is_some_and(|path| path.components().any(|part| part.as_os_str() == "18787"))
}
