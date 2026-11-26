//! Connection, sending and desktop UI implementations; wiring only.

#[cfg(test)]
pub(crate) mod core_client;
pub(crate) mod device;
mod execution;
pub(crate) mod handshake;
pub(crate) mod http;
mod identity;
mod mention;
mod run_log;
pub(crate) mod runner;
pub(crate) mod send;
pub(crate) mod term_uri;
pub(crate) mod theme;
pub(crate) mod tui;

pub(crate) fn saved_name() -> Option<String> {
    identity::saved_name()
}

pub struct ClientOpts {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub name: Option<String>,
    pub allow_tools: bool,
    pub accept_dm: bool,
    pub edit: bool,
    pub data: std::path::PathBuf,
}
