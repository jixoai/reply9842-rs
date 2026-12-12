//! Session error type.

use thiserror::Error;

use r9842_wire::{DecodeError, EncodeError, ErrorCode, ErrorFrame};

/// Errors returned by [`Session`](crate::Session) operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The underlying byte stream failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// A frame could not be decoded (bad magic/version/type, bad lengths,
    /// truncated payload).
    #[error("frame decode failed: {0}")]
    Frame(#[from] DecodeError),

    /// A payload could not be encoded, or a typed payload failed to decode.
    #[error("frame payload error: {0}")]
    Payload(String),

    /// The codec rejected compressed response data.
    #[error("codec error: {0}")]
    Codec(#[from] r9842_codec::Error),

    /// The peer sent a frame that is not valid in this session state, or a
    /// frame carried an unexpected request id.
    #[error("protocol violation: {0}")]
    Protocol(String),

    /// The proxy acknowledged `CONNECT`, but the TLS handshake over the tunnel
    /// it opened never completed.
    ///
    /// Deliberately separate from [`Self::Protocol`]: no session frame was
    /// exchanged, so calling it a protocol violation would point the reader at
    /// the server or its certificate. The message names the target and the
    /// phase and then the actionable fixes; it is produced by the transport
    /// layer's proxy-tunnel attribution and forwarded verbatim.
    #[error("{0}")]
    ProxyTunnel(String),

    /// A request- or connection-level `ERROR` frame.
    ///
    /// The frame is kept intact: the wire `retryable` byte is authoritative
    /// (`docs/wire-v3.md` §8).
    #[error(
        "remote error {code}: {message}",
        code = .0.code.as_u16(),
        message = .0.message
    )]
    Remote(ErrorFrame),

    /// The server cannot continue from existing delta/resume state; the
    /// caller should re-issue the request (this is not a failure).
    #[error("delta miss for request {request_id} (idem_key {idem_key:?})")]
    DeltaMiss {
        /// Request that was rejected.
        request_id: u64,
        /// Identity of the logical request, for a full re-issue.
        idem_key: [u8; 32],
    },

    /// The requested resume is not available server-side.
    #[error("resume miss for request {request_id}")]
    ResumeMiss {
        /// Request id whose resume was rejected.
        request_id: u64,
    },

    /// The server rejected the auth token.
    #[error("authentication failed")]
    AuthFailed,

    /// A negotiated-feature requirement was violated.
    #[error("unsupported feature: {0}")]
    UnsupportedFeature(String),

    /// A phase exceeded its deadline.
    #[error("timeout while waiting for {phase}")]
    Timeouts {
        /// Human-readable phase name, e.g. `response head`.
        phase: &'static str,
    },

    /// A second request was attempted while a response reader was alive.
    #[error("session is busy: a request is already in flight")]
    SessionBusy,

    /// The connection reached EOF before the expected frame.
    #[error("connection closed by peer")]
    ConnectionClosed,

    /// The session is unusable after a failed/abandoned exchange and must be
    /// closed; see the crate-level cancellation-safety notes.
    #[error("session is unusable: {0}")]
    Unusable(&'static str),
}

impl SessionError {
    pub(crate) fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol(message.into())
    }

    pub(crate) fn encode(error: EncodeError) -> Self {
        Self::Payload(error.to_string())
    }

    pub(crate) fn unexpected(frame_type: r9842_wire::FrameType, phase: &str) -> Self {
        Self::Protocol(format!(
            "unexpected {frame_type} frame while waiting for {phase}"
        ))
    }

    /// Maps a decoded `ERROR` frame received during the handshake onto the
    /// dedicated variants required by `docs/phase1-contracts.md`.
    pub(crate) fn handshake_remote(error: ErrorFrame) -> Self {
        match error.code {
            ErrorCode::AuthFailed | ErrorCode::AuthRequired => Self::AuthFailed,
            ErrorCode::UnsupportedFeature => Self::UnsupportedFeature(error.message),
            ErrorCode::BadVersion | ErrorCode::BadFrame => Self::Protocol(format!(
                "server rejected the handshake: {} {}",
                error.code, error.message
            )),
            _ => Self::Remote(error),
        }
    }
}
