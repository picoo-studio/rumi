//! Socket options that keep a session from going silent on the wire.

use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;

/// Idle time before the first TCP keepalive probe.
/// Remote sessions were dropping after ~30s of silence (the old presence interval).
pub const TCP_KEEPIDLE: Duration = Duration::from_secs(10);
/// Interval between subsequent keepalive probes.
pub const TCP_KEEPINTVL: Duration = Duration::from_secs(5);

/// Enable TCP_NODELAY and a short TCP keepalive on a connected stream.
pub fn tune_socket(sock: &TcpStream) {
    let _ = sock.set_nodelay(true);
    let ka = TcpKeepalive::new()
        .with_time(TCP_KEEPIDLE)
        .with_interval(TCP_KEEPINTVL);
    let _ = SockRef::from(sock).set_tcp_keepalive(&ka);
}
