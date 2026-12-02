//! Transports for reply9842.
//!
//! - TCP + TLS with ALPN `reply9842/3` (required).
//! - QUIC with the same ALPN (optional feature).
//! - Outbound proxy dialers (HTTP CONNECT / SOCKS5) and source binding for
//!   TUN/fake-IP environments, both feature-gated.
//!
//! This crate is wire-agnostic: it returns byte streams. Session framing lives
//! in `r9842-wire`.
