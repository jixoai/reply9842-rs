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

    /// The proxy accepted `CONNECT`, but no TLS handshake followed over the
    /// tunnel it opened.
    ///
    /// `CONNECT 200` does **not** prove the proxy reached the target: a
    /// rule-based router (Clash, mihomo, sing-box, ...) may answer `CONNECT`
    /// before it has connected upstream, and the same symptom also comes from
    /// a closed/resetting target port, a handshake that outlives the deadline
    /// because the proxy adds a hop, or a reset injected on the path. So this
    /// variant names the phase and the underlying failure, lists those causes
    /// without picking one, and carries a verification order (direct dial
    /// first). It is deliberately distinct from [`Self::Timeout`], [`Self::Tls`]
    /// and [`Self::Io`], which stay in use for direct dials and for failures
    /// where the server demonstrably answered TLS.
    #[error("{message}\n{hint}")]
    ProxyTunnel {
        /// Authority sent in the `CONNECT` request.
        target: String,
        /// Phase that failed, e.g. `"TLS handshake"`.
        phase: &'static str,
        /// Deadline when the failure was a timeout.
        timeout: Option<Duration>,
        /// One-line summary of what was observed.
        message: String,
        /// Multi-cause explanation and the order to verify them in.
        hint: String,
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

    /// A proxy-path failure that keeps its underlying error in the chain.
    ///
    /// Used where the cause matters for diagnosis (a refused proxy socket, a
    /// failed proxy DNS lookup) even though the message must carry the proxy
    /// attribution: the `proxy error:` prefix and the proxy's `host:port` are
    /// what the failure buckets key on (#23).
    pub(crate) fn proxy_with_source(
        message: impl Into<String>,
        source: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self::Proxy {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }

    pub(crate) fn quic_with_source(source: impl Error + Send + Sync + 'static) -> Self {
        Self::Quic {
            message: source.to_string(),
            source: Some(Box::new(source)),
        }
    }
}
