//! Active Hub endpoint shared by local agent tools.
//!
//! A client may connect through a fallback candidate or switch Hub at runtime;
//! tools must follow the Hub that is actually connected, not the startup options.

use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Mutex;

use crate::client::device::HubCandidate;

static CURRENT: Mutex<Option<HubCandidate>> = Mutex::new(None);

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_matches(['[', ']']).to_string();
    if IpAddr::from_str(&host).is_ok_and(|ip| ip.is_unspecified()) {
        "127.0.0.1".into()
    } else {
        host
    }
}

pub(crate) fn configure(host: &str, port: u16, token: &str) {
    if let Ok(mut current) = CURRENT.lock() {
        *current = Some(HubCandidate {
            host: normalize_host(host),
            port,
            token: token.into(),
        });
    }
}

pub(crate) fn current() -> Option<HubCandidate> {
    CURRENT.lock().ok().and_then(|current| current.clone())
}
