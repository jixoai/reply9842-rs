//! Transports for reply9842.
//!
//! - [`tls`]: TCP + TLS with ALPN `reply9842/3` (required).
//! - `quic` (feature): QUIC with the same ALPN, one bidirectional stream per
//!   session.
//! - `proxy` (feature): outbound proxy dialing.
//! - `source` (feature): source-address-bound TCP dialing.
//!
//! This crate is wire-agnostic: it returns byte streams. Session framing lives
//! in `r9842-wire`.

use std::time::Duration;

mod error;
mod verifier;

pub mod tls;

#[cfg(feature = "bind-source")]
pub mod source;

#[cfg(feature = "proxy-dial")]
pub mod proxy;

#[cfg(feature = "quic")]
pub mod quic;

pub use error::TransportError;

/// ALPN protocol identifier required by wire protocol v3.
pub const ALPN: &[u8] = b"reply9842/3";

/// String form of [`ALPN`].
pub const ALPN_STR: &str = "reply9842/3";

/// Default TLS and QUIC handshake timeout (wire v3 §9).
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default TCP connect deadline for direct dials.
///
/// Kept separate from [`DEFAULT_HANDSHAKE_TIMEOUT`] so a server that accepts
/// SYNs but never completes the TLS handshake still gets a bounded total dial
/// time.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
