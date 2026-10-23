//! Wire format and a chat TCP client for rumi.
//!
//! A frame is a 4-byte little-endian length prefix followed by one JSON
//! object. The object is tagged with `t`. [`protocol`] holds `ClientMsg`,
//! `ServerMsg`, `Hist`, `Phase`, and `Scope`.
//!
//! [`client::Client`] joins a hub that is already running (`rumi serve`).
//! Phone clients use [`client::Join::chat`]: `agent = false` and
//! `editor = false`. Copilot and workspace edit stay on the desktop
//! `rumi --edit` process.

pub mod client;
pub mod protocol;
pub mod wire;
