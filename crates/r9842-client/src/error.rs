//! Error types for the client kernel.
//!
//! Every public entry point returns [`ClientError`]; the tunnel-facing layer
//! re-exports [`r9842_session::SessionError`] so the client and the session
//! crate agree on one error type instead of drifting conversions. Library code
//! never unwraps or panics on operational input.

use std::io;
use std::net::SocketAddr;

pub use r9842_session::SessionError;

/// Errors produced while starting or running the embedded client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// The local listener could not be bound.
    #[error("failed to bind local listener {addr}: {source}")]
    Bind {
        /// Address that was requested.
        addr: SocketAddr,
        /// Underlying socket error.
        #[source]
        source: io::Error,
    },

    /// The configuration is internally inconsistent.
    #[error("invalid client configuration: {message}")]
    Config {
        /// Human-readable description.
        message: String,
    },

    /// A layer was requested in a configuration that cannot honour it.
    #[error("feature layer `{layer}` is not supported: {reason}")]
    UnsupportedFeature {
        /// Layer name: `delta` or `downlink-zstd`.
        layer: &'static str,
        /// Human-readable description.
        reason: &'static str,
    },

    /// The dedicated runtime thread could not be created or reported back.
    #[error("client runtime thread failed: {message}")]
    Thread {
        /// Human-readable description.
        message: String,
    },

    /// The derived idem key was all zero, which v3 forbids on the wire.
    #[error("derived idem key is all zero")]
    ZeroIdemKey,

    /// A tunnel session failed in a way that is not attributed to a route.
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Client-side helpers the session crate does not provide.
///
/// `r9842_session::SessionError` is a foreign type, so these live in an
/// extension trait instead of an inherent `impl`.
pub trait SessionErrorExt {
    /// Whether a response that failed mid-stream may be continued with
    /// `RESUME`.
    ///
    /// `false` for protocol-level corruption and for local misuse: replaying
    /// from a byte offset would only repeat the same failure.
    fn is_resumable(&self) -> bool;

    /// A short diagnostic string suitable for a failed
    /// [`Record`](crate::Record).
    fn summary(&self) -> String;
}

impl SessionErrorExt for SessionError {
    fn is_resumable(&self) -> bool {
        match self {
            Self::Io(_) | Self::ConnectionClosed | Self::Timeouts { .. } => true,
            // An abandoned exchange is recoverable only by starting a brand
            // new session on the same route; that is exactly what the resume
            // loop does.
            Self::Unusable(_) => true,
            _ => false,
        }
    }

    fn summary(&self) -> String {
        self.to_string()
    }
}

/// Error surfaced through the streaming response body.
///
/// Sending one of these to hyper closes the downstream connection without a
/// clean chunked terminator, which is how a truncated tunnel response is
/// reported to the local HTTP client.
#[derive(Debug, thiserror::Error)]
#[error("stream aborted: {message}")]
pub struct StreamError {
    /// Human-readable reason.
    pub message: String,
}

impl StreamError {
    /// Creates a stream error from a displayable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}
