//! Source-address-bound TCP dialing (feature `bind-source`).
//!
//! This survives TUN fake-IP hijacking by binding the outbound socket to a
//! chosen local address before connecting.
//!
//! Binding to a specific network device (`SO_BINDTODEVICE` and friends) is not
//! implemented yet; doing so portably requires platform-specific code outside
//! the `unsafe`-free boundary of this crate.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;

use crate::error::TransportError;

/// Local-address selection for an outbound TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceBinding {
    /// Let the operating system choose the source address.
    Any,
    /// Bind to this local IP with an ephemeral port.
    Ip(IpAddr),
    /// Bind to this exact local socket.
    Socket(SocketAddr),
}

impl SourceBinding {
    /// Binds to a local IP with an ephemeral port.
    pub fn from_ip(ip: IpAddr) -> Self {
        Self::Ip(ip)
    }

    /// Binds to an exact local socket.
    pub fn from_socket(addr: SocketAddr) -> Self {
        Self::Socket(addr)
    }
}

/// Connects to `remote` after binding the socket according to `source`.
///
/// The source family must match the remote family; the OS reports a mismatch
/// as an I/O error.
pub async fn connect_tcp(
    remote: SocketAddr,
    source: SourceBinding,
    connect_timeout: Duration,
) -> Result<TcpStream, TransportError> {
    let socket = match remote {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    match source {
        SourceBinding::Any => {}
        SourceBinding::Ip(ip) => socket.bind(SocketAddr::new(ip, 0))?,
        SourceBinding::Socket(addr) => socket.bind(addr)?,
    }
    let stream = timeout(connect_timeout, socket.connect(remote))
        .await
        .map_err(|_| TransportError::Timeout {
            phase: "TCP connect",
            timeout: connect_timeout,
        })??;
    stream.set_nodelay(true)?;
    Ok(stream)
}
