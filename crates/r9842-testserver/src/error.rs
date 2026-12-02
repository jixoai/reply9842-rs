//! Errors produced while starting or supervising the test server.
//!
//! Per-connection failures never escape into [`Error`]: a peer that sends a
//! bad frame or disconnects affects only its own connection, which the server
//! closes after reporting a wire `ERROR`.

use thiserror::Error;

use r9842_wire::DecodeError;

/// Result alias for test-server startup and supervision.
pub type Result<T> = std::result::Result<T, Error>;

/// A startup or supervision failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// The `upstream` argument is not an absolute plain-HTTP base URL.
    #[error("invalid upstream base {value:?}: {reason}")]
    InvalidUpstream {
        /// The rejected value.
        value: String,
        /// Why it was rejected.
        reason: &'static str,
    },

    /// The certificate or key cannot be loaded into a rustls server config.
    #[error("invalid TLS material: {0}")]
    Tls(#[from] r9842_transport::TransportError),

    /// The listen socket could not be bound.
    #[error("cannot bind the listen address: {source}")]
    Bind {
        /// Underlying socket error.
        #[source]
        source: std::io::Error,
    },

    /// A [`ServerOptions`](crate::ServerOptions) value is unusable.
    #[error("invalid configuration for `{field}`: {reason}")]
    Config {
        /// Offending field.
        field: &'static str,
        /// Why the value is invalid.
        reason: &'static str,
    },

    /// The accept-loop task panicked or did not stop in time.
    #[error("server task ended abnormally: {0}")]
    Task(String),
}

/// A protocol error the server reports to the client with an `ERROR` frame.
///
/// The code is the numeric wire value from `docs/wire-v3.md` §8; the message
/// is bounded and ASCII-safe so it always encodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireError {
    /// Numeric wire error code.
    pub(crate) code: u16,
    /// Human-readable diagnostic.
    pub(crate) message: String,
}

impl WireError {
    /// Creates an error with the given wire code.
    pub(crate) fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Maps a wire decode failure onto the closest protocol error code.
pub(crate) fn decode_error(error: &DecodeError) -> WireError {
    let code = match error {
        DecodeError::InvalidRequest(_) => 1007,
        DecodeError::UnsupportedProtocolVersion(_) | DecodeError::UnsupportedVersion { .. } => 1002,
        DecodeError::PayloadTooLarge { .. }
        | DecodeError::HeaderBlockTooLarge { .. }
        | DecodeError::TooManyHeaders { .. } => 1006,
        _ => 1001,
    };
    WireError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_decode_errors_to_codes() {
        let error = DecodeError::UnknownFrameType(0x7f);
        assert_eq!(decode_error(&error).code, 1001);
        let error = DecodeError::UnsupportedProtocolVersion(2);
        assert_eq!(decode_error(&error).code, 1002);
        let error = DecodeError::PayloadTooLarge { len: 1, max: 0 };
        assert_eq!(decode_error(&error).code, 1006);
    }
}
