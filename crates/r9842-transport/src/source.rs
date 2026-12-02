//! Source-address-bound TCP dialing (feature `bind-source`).
//!
//! This survives TUN fake-IP hijacking by binding the outbound socket to a
//! chosen local address before connecting.
//!
//! Binding to a specific network device (`SO_BINDTODEVICE` and friends) is not
//! implemented yet; doing so portably requires platform-specific code outside
//! the `unsafe`-free boundary of this crate.
//!
//! The returned [`TcpStream`] is a plain TCP socket. To run TLS over it, pass it
//! to [`TlsConnector::connect_over`](crate::tls::TlsConnector::connect_over) or
//! use [`TlsConnector::connect_bound`](crate::tls::TlsConnector::connect_bound).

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

    fn local_ip(self) -> Option<IpAddr> {
        match self {
            Self::Any => None,
            Self::Ip(ip) => Some(ip),
            Self::Socket(addr) => Some(addr.ip()),
        }
    }
}

/// Connects to `remote` after binding the socket according to `source`.
///
/// The source family must match the remote family; a mismatch is rejected with
/// [`TransportError::SourceFamilyMismatch`] before any socket is created. Bind
/// failures keep the requested local address in [`TransportError::Bind`] and
/// connect failures keep the remote address in [`TransportError::Connect`].
/// The TCP connect is bounded by `connect_timeout`.
pub async fn connect_tcp(
    remote: SocketAddr,
    source: SourceBinding,
    connect_timeout: Duration,
) -> Result<TcpStream, TransportError> {
    if let Some(local_ip) = source.local_ip() {
        if local_ip.is_ipv4() != remote.is_ipv4() {
            return Err(TransportError::SourceFamilyMismatch {
                local: local_ip,
                remote,
            });
        }
    }

    let socket = match remote {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    match source {
        SourceBinding::Any => {}
        SourceBinding::Ip(ip) => {
            let addr = SocketAddr::new(ip, 0);
            socket
                .bind(addr)
                .map_err(|source| TransportError::Bind { addr, source })?;
        }
        SourceBinding::Socket(addr) => {
            socket
                .bind(addr)
                .map_err(|source| TransportError::Bind { addr, source })?;
        }
    }
    let stream = timeout(connect_timeout, socket.connect(remote))
        .await
        .map_err(|_| TransportError::Timeout {
            phase: "TCP connect",
            timeout: connect_timeout,
        })?
        .map_err(|source| TransportError::Connect {
            addr: remote,
            source,
        })?;
    stream.set_nodelay(true)?;
    Ok(stream)
}
