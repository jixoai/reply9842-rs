//! Transport error type.

use std::error::Error;
use std::io;
use std::net::{IpAddr, SocketAddr};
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

    /// The local socket could not be bound to the requested source address.
    #[error("binding local socket {addr} failed: {source}")]
    Bind {
        /// Local address that was requested.
        addr: SocketAddr,
        /// Underlying socket error.
        #[source]
        source: io::Error,
    },

    /// The requested source address and the remote address use different
    /// address families.
    #[error(
        "source address {local} and remote address {remote} belong to different address families"
    )]
    SourceFamilyMismatch {
        /// Local address that was requested.
        local: IpAddr,
        /// Remote address that was requested.
        remote: SocketAddr,
    },

    /// A host name could not be resolved.
    #[error("DNS lookup for {host}:{port} failed: {source}")]
    Dns {
        /// Host name that was resolved.
        host: String,
        /// Port that was passed to the resolver.
        port: u16,
        /// Underlying resolver or socket error.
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

    /// The proxy acknowledged `CONNECT`, but the TLS handshake over the tunnel
    /// it opened did not complete.
    ///
    /// This is deliberately not [`Self::Timeout`], [`Self::Tls`] or
    /// [`Self::Io`]: once the proxy has answered `CONNECT`, a handshake that
    /// receives no bytes is evidence about the path the proxy chose — a
    /// rule-based router that sends the flow into a node which cannot reach
    /// the target port — not about the target's deadline or certificate. The
    /// same timeout on a direct dial stays [`Self::Timeout`].
    #[error("{message}")]
    ProxyTunnel {
        /// Authority sent in the `CONNECT` request.
        target: String,
        /// Phase that failed, e.g. `"TLS handshake"`.
        phase: &'static str,
        /// Deadline when the failure was a timeout.
        timeout: Option<Duration>,
        /// Full diagnostic: what happened, why it is the proxy path, and what
        /// the operator can do. Built by the TLS connector's proxy entry
        /// points.
        message: String,
        /// Underlying failure when the phase failed rather than timed out.
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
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
        /// Underlying quinn error, kept for typed inspection and error chains.
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
    },

    /// Proxy negotiation failed.
    #[error("proxy error: {message}")]
    Proxy {
        /// Human-readable description.
        message: String,
        /// Underlying error, if the failure was caused by one.
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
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

    pub(crate) fn proxy(message: impl Into<String>) -> Self {
        Self::Proxy {
            message: message.into(),
            source: None,
        }
    }

    pub(crate) fn quic_with_source(source: impl Error + Send + Sync + 'static) -> Self {
        Self::Quic {
            message: source.to_string(),
            source: Some(Box::new(source)),
        }
    }
}
