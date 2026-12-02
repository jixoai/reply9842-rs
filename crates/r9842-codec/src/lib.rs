//! Compression and content identity for reply9842.
//!
//! - dcz2: 40-byte header + zstd stream using a raw content dictionary with no
//!   dictionary ID (RFC 9842 §5 shape).
//! - plain zstd for request/response bodies.
//! - BLAKE3-256 for internal addressing and integrity; SHA-256 for the dcz2
//!   header dictionary hash.
//!
//! See `docs/wire-v3.md` §7.
