//! Wire error codes used by the test server, plus upstream failure mapping.
//!
//! The numeric values come from `docs/wire-v3.md` §8. They live here so the
//! session and the upstream client agree on one mapping.

use crate::error::Error;

/// `1001 BAD_FRAME`.
pub(crate) const BAD_FRAME: u16 = 1001;
/// `1002 BAD_VERSION`.
pub(crate) const BAD_VERSION: u16 = 1002;
/// `1003 UNSUPPORTED_FEATURE`.
pub(crate) const UNSUPPORTED_FEATURE: u16 = 1003;
/// `1006 FRAME_TOO_LARGE`.
pub(crate) const FRAME_TOO_LARGE: u16 = 1006;
/// `1007 INVALID_REQUEST`.
pub(crate) const INVALID_REQUEST: u16 = 1007;
/// `1008 SESSION_BUSY`.
pub(crate) const SESSION_BUSY: u16 = 1008;
/// `1009 TIMEOUT_NO_HEAD`.
pub(crate) const TIMEOUT_NO_HEAD: u16 = 1009;
/// `1011 INTEGRITY_MISMATCH`.
pub(crate) const INTEGRITY_MISMATCH: u16 = 1011;
/// `2001 UPSTREAM_CONNECT`.
pub(crate) const UPSTREAM_CONNECT: u16 = 2001;
/// `2002 UPSTREAM_TIMEOUT`.
pub(crate) const UPSTREAM_TIMEOUT: u16 = 2002;
/// `2003 UPSTREAM_RESET`.
pub(crate) const UPSTREAM_RESET: u16 = 2003;
/// `2004 UPSTREAM_BAD_RESPONSE`.
pub(crate) const UPSTREAM_BAD_RESPONSE: u16 = 2004;
/// `4001 DOWNSTREAM_GONE`.
///
/// Reported when a non-retained response could not be written because the
/// downstream stopped consuming it. The un-retained path applies backpressure
/// instead of buffering the body, so its stall surfaces here rather than as
/// unbounded memory growth.
pub(crate) const DOWNSTREAM_GONE: u16 = 4001;
/// `9001 INTERNAL`.
///
/// Reported when the server's own machinery failed mid-response — today only a
/// downlink zstd encoder error. Not attributable to upstream or client
/// behaviour, which is why it gets its own code instead of reusing a
/// `1011 INTEGRITY_MISMATCH` that would blame the client's bytes.
pub(crate) const INTERNAL: u16 = 9001;

/// How an upstream exchange failed before a response head was available.
#[derive(Debug)]
pub(crate) enum UpstreamFailure {
    /// TCP connect or the HTTP/1 handshake failed.
    Connect,
    /// The upstream did not send a response head in time.
    TimeoutNoHead,
    /// The upstream sent a response that hyper could not parse.
    BadResponse,
    /// The request could not be represented as HTTP/1.1.
    Invalid(Error),
}

impl UpstreamFailure {
    /// Wire code for this failure.
    pub(crate) fn code(&self) -> u16 {
        match self {
            Self::Connect => UPSTREAM_CONNECT,
            Self::TimeoutNoHead => TIMEOUT_NO_HEAD,
            Self::BadResponse => UPSTREAM_BAD_RESPONSE,
            Self::Invalid(_) => INVALID_REQUEST,
        }
    }

    /// Diagnostic message for this failure.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Connect => "cannot connect to the upstream".to_owned(),
            Self::TimeoutNoHead => "the upstream produced no response head in time".to_owned(),
            Self::BadResponse => "the upstream response could not be parsed".to_owned(),
            Self::Invalid(error) => error.to_string(),
        }
    }
}
