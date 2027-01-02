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
    /// [`Record`](crate::Record) column.
    fn summary(&self) -> String;

    /// The long explanation, when this error has one.
    ///
    /// Only [`SessionError::ProxyTunnel`] carries a second paragraph (the
    /// possible causes and the verification order). A short record
    /// (`.summary()`) goes in a narrow column; the full text goes to
    /// `Record::err_hint` and to the diagnostics pane.
    fn hint(&self) -> Option<String>;
}

impl SessionErrorExt for SessionError {
    /// A mid-stream `ERROR` frame is resumable exactly when the wire said so.
    ///
    /// `docs/wire-v3.md` §8 makes the decoded `retryable` byte authoritative
    /// (`2003 UPSTREAM_RESET` / `3001 STORAGE_IO` are resumable on the wire;
    /// `1011 INTEGRITY_MISMATCH` is not). Local transport failures are always
    /// resumable: the response bytes are intact on the server, only the
    /// connection died.
    fn is_resumable(&self) -> bool {
        match self {
            Self::Io(_) | Self::ConnectionClosed | Self::Timeouts { .. } => true,
            // An abandoned exchange is recoverable only by starting a brand
            // new session; the resume loop tries the recorded route and then
            // its alternates.
            Self::Unusable(_) => true,
            // The wire byte decides for remote errors. A connection-level
            // ERROR (`request_id == 0`) is excluded: it closes the connection
            // and signals a fatal condition, so only a fresh request (not a
            // resume of this byte stream) can make progress.
            Self::Remote(frame) => {
                frame.request_id != 0
                    && frame.is_retryable()
                    && !matches!(
                        frame.code,
                        r9842_wire::ErrorCode::Canceled
                            | r9842_wire::ErrorCode::AuthFailed
                            | r9842_wire::ErrorCode::AuthRequired
                            | r9842_wire::ErrorCode::UnsupportedFeature
                    )
            }
            _ => false,
        }
    }

    fn summary(&self) -> String {
        match self {
            // A proxy failure's `Display` is two paragraphs; a record column
            // has one row to spend, so it gets the observation only. The
            // explanation travels in `hint()`/`Record::err_hint`.
            Self::ProxyTunnel { message, .. } => message.clone(),
            _ => self.to_string(),
        }
    }

    fn hint(&self) -> Option<String> {
        match self {
            Self::ProxyTunnel { hint, .. } => Some(hint.clone()),
            _ => None,
        }
    }
}

/// Pre-head retry policy for a failure observed before any response head.
///
/// Lives next to [`SessionErrorExt::is_resumable`] because both decisions must
/// follow the same rule: `docs/wire-v3.md` §8 makes the decoded `retryable`
/// byte authoritative, so a retryable=0 `ERROR` is neither retried on another
/// route nor resumed. Local transport failures are retried: no server processed
/// the request. `SessionBusy` and the handshake-level auth/feature errors are
/// local or permanent, not route faults.
#[must_use]
pub fn retryable_before_head(error: &SessionError) -> bool {
    match error {
        SessionError::Remote(frame) => frame.request_id != 0 && frame.is_retryable(),
        SessionError::AuthFailed
        | SessionError::UnsupportedFeature(_)
        | SessionError::SessionBusy => false,
        _ => true,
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

#[cfg(test)]
mod tests {
    use r9842_wire::{ErrorCode, ErrorFrame};

    use super::*;

    fn remote(request_id: u64, code: ErrorCode, retryable: bool) -> SessionError {
        SessionError::Remote(ErrorFrame {
            request_id,
            code,
            retryable,
            message: "test".to_owned(),
        })
    }

    #[test]
    fn wire_retryable_zero_errors_are_neither_retried_nor_resumed() {
        for code in [
            ErrorCode::BadFrame,
            ErrorCode::InvalidRequest,
            ErrorCode::IntegrityMismatch,
            ErrorCode::FrameTooLarge,
        ] {
            let error = remote(7, code, false);
            assert!(!retryable_before_head(&error), "{code:?}");
            assert!(!error.is_resumable(), "{code:?}");
        }
    }

    #[test]
    fn wire_retryable_errors_are_retried_and_resumed() {
        for code in [
            ErrorCode::UpstreamReset,
            ErrorCode::StorageIo,
            ErrorCode::TimeoutNoHead,
            ErrorCode::SessionBusy,
        ] {
            let error = remote(7, code, true);
            assert!(retryable_before_head(&error), "{code:?}");
            assert!(error.is_resumable(), "{code:?}");
        }
    }

    #[test]
    fn the_wire_byte_wins_over_the_codes_table() {
        // A server may mark 1011 retryable (or 2003 not): the byte decides.
        assert!(retryable_before_head(&remote(
            7,
            ErrorCode::IntegrityMismatch,
            true
        )));
        assert!(!retryable_before_head(&remote(
            7,
            ErrorCode::UpstreamReset,
            false
        )));
        assert!(remote(7, ErrorCode::IntegrityMismatch, true).is_resumable());
        assert!(!remote(7, ErrorCode::UpstreamReset, false).is_resumable());
    }

    #[test]
    fn connection_level_errors_are_not_retried_as_the_same_exchange() {
        let error = remote(0, ErrorCode::Internal, true);
        assert!(!retryable_before_head(&error));
        assert!(!error.is_resumable());
    }

    #[test]
    fn auth_and_unsupported_features_never_retry() {
        assert!(!retryable_before_head(&SessionError::AuthFailed));
        assert!(!retryable_before_head(&SessionError::UnsupportedFeature(
            "x".to_owned()
        )));
        assert!(!retryable_before_head(&SessionError::SessionBusy));
        // A retryable CANCELED is still not resumed: the server keeps nothing.
        assert!(!remote(7, ErrorCode::Canceled, true).is_resumable());
    }

    #[test]
    fn local_transport_failures_stay_retryable_and_resumable() {
        assert!(retryable_before_head(&SessionError::ConnectionClosed));
        assert!(retryable_before_head(&SessionError::Unusable("x")));
        assert!(SessionError::ConnectionClosed.is_resumable());
    }
}
