//! Transport error type.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

/// Errors produced while establishing or running a transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The TCP connection to the remote endpoint could not be established.
    #[error("TCP connect to {addr} failed: {source}")]
    Connect {
        /// Address that was dialed.
        addr: SocketAddr,
        /// Underlying socket error.
        #[source]
        source: io::Error,
    },

    /// A handshake or connect phase exceeded its deadline.
    #[error("{phase} timed out after {timeout:?}")]
    Timeout {
        /// Phase that timed out, e.g. `"TLS handshake"`.
        phase: &'static str,
        /// Configured deadline.
        timeout: Duration,
    },

    /// The TLS handshake failed for a protocol reason (certificate, alert,
    /// version mismatch, ...).
    #[error("TLS handshake failed: {source}")]
    Tls {
        /// Error raised by rustls, wrapped by tokio-rustls.
        #[source]
        source: io::Error,
    },

    /// ALPN negotiation did not select [`ALPN`](crate::ALPN).
    #[error("ALPN negotiation failed: got {negotiated:?}, expected {expected}")]
    Alpn {
        /// Protocol the peer selected, if any.
        negotiated: Option<String>,
        /// Protocol this transport requires.
        expected: &'static str,
    },

    /// A socket or stream I/O operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),

    /// Certificate, key or TLS configuration could not be built.
    #[error("invalid transport configuration: {message}")]
    Config {
        /// Human-readable description.
        message: String,
    },

    /// QUIC connection or stream setup failed.
    #[error("QUIC error: {message}")]
    Quic {
        /// Human-readable description.
        message: String,
    },

    /// Proxy negotiation failed.
    #[error("proxy error: {message}")]
    Proxy {
        /// Human-readable description.
        message: String,
    },

    /// A feature is compiled in but the requested capability is not implemented
    /// yet.
    #[error("{what} is not implemented yet")]
    Unsupported {
        /// Capability that was requested.
        what: &'static str,
    },
}

impl TransportError {
    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::Config {
            message: message.into(),
        }
    }
}
