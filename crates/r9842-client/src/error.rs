//! Error types for the client kernel.
//!
//! Every public entry point returns [`ClientError`]; the tunnel-facing layer
//! has its own [`SessionError`] so the wire adapter can stay independent of the
//! HTTP side. Library code never unwraps or panics on operational input.

use std::io;
use std::net::SocketAddr;

use r9842_wire::{DecodeError, EncodeError, ErrorFrame};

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

    /// A layer was switched `On` although Phase 1 does not implement it.
    #[error("feature layer `{layer}` = On is not implemented in Phase 1")]
    UnsupportedFeature {
        /// Layer name: `delta` or `downlink-zstd`.
        layer: &'static str,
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

/// Errors from the wire-level session adapter.
///
/// This mirrors the variants required by `docs/phase1-contracts.md` for
/// `r9842-session`. The adapter in this crate is a Phase 1 stand-in so the
/// client can compile and be tested before the session crate merges; the
/// client-facing semantics are the contract's.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// Socket read/write failure, including a peer closing the connection.
    #[error("tunnel I/O failed: {source}")]
    Io {
        /// Underlying socket error.
        #[source]
        source: io::Error,
    },

    /// A frame could not be decoded.
    #[error("tunnel frame decode failed: {source}")]
    Frame {
        /// Decoder error.
        #[source]
        source: DecodeError,
    },

    /// A frame could not be encoded (invalid method/path/header or oversized).
    #[error("tunnel frame encode failed: {source}")]
    Encode {
        /// Encoder error.
        #[source]
        source: EncodeError,
    },

    /// A frame arrived that the state machine did not expect at this point.
    #[error("tunnel protocol error: {message}")]
    Protocol {
        /// Human-readable description.
        message: String,
    },

    /// A request- or connection-level `ERROR` frame arrived.
    #[error("server error frame: {frame:?}")]
    Remote {
        /// The decoded error frame.
        frame: ErrorFrame,
    },

    /// The server cannot resolve the delta base; the caller may re-issue the
    /// same logical request before any response head.
    #[error("delta miss for request {request_id}")]
    DeltaMiss {
        /// Request that missed.
        request_id: u64,
        /// Identity of the logical request, unchanged on the re-issue.
        idem_key: [u8; 32],
    },

    /// A requested resume cannot continue (expired, non-reusable, unknown).
    #[error("resume miss for request {request_id}")]
    ResumeMiss {
        /// Request whose retention is gone.
        request_id: u64,
    },

    /// HELLO was rejected: token mismatch or token required.
    #[error("tunnel authentication failed")]
    AuthFailed,

    /// A negotiated capability is missing or was not implemented locally.
    #[error("unsupported tunnel feature: {message}")]
    UnsupportedFeature {
        /// Human-readable description.
        message: String,
    },

    /// A bounded phase exceeded its deadline.
    #[error("{phase} timed out")]
    Timeout {
        /// Phase name, e.g. `"response head"`.
        phase: &'static str,
    },

    /// A second request was started while a reader was still alive.
    #[error("tunnel session busy: a response is already in flight")]
    SessionBusy,

    /// The peer closed the connection without a terminator.
    #[error("tunnel connection closed by peer")]
    Closed,
}

impl From<io::Error> for SessionError {
    fn from(source: io::Error) -> Self {
        Self::Io { source }
    }
}

impl SessionError {
    /// Whether a disconnected response may be continued with `RESUME`.
    ///
    /// `false` for protocol-level corruption: replaying from a byte offset
    /// would only repeat the same failure.
    #[must_use]
    pub const fn is_resumable(&self) -> bool {
        matches!(self, Self::Io { .. } | Self::Closed | Self::Timeout { .. })
    }

    /// A short diagnostic string suitable for a failed [`Record`](crate::Record).
    #[must_use]
    pub fn summary(&self) -> String {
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
