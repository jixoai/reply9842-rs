//! Compression and content identity for reply9842.
//!
//! This crate is deliberately free of sockets, frames and async runtimes. It
//! owns three things:
//!
//! - **Content identity** ([`BaseId`], [`DictSha`]): BLAKE3-256 is used for
//!   internal addressing and integrity; SHA-256 identifies the dictionary in
//!   the dcz2 header.
//! - **dcz2** (`dcz2` feature, enabled by default): the 40-byte dcz2 header
//!   followed by a zstd stream compressed against a raw content dictionary
//!   with no dictionary ID in the frame header and CRC enabled.
//! - **Plain zstd** (`zstd` feature, enabled by default): one-shot
//!   [`compress`]/[`decompress`] plus streaming [`StreamEncoder`] /
//!   [`StreamDecoder`] wrappers. The encoder exposes [`StreamEncoder::flush`],
//!   which ends the current zstd block so a decoder can consume the plaintext
//!   written so far; this is what the SSE downlink uses on its 4 KiB / 200 ms
//!   flush policy.
//!
//! See `docs/wire-v3.md` §7 for the normative wire layout.
//!
//! # Feature gates
//!
//! | feature | default | enables |
//! |---|---|---|
//! | `zstd` | yes | plain zstd |
//! | `dcz2` | yes | dcz2, [`BaseId`], [`DictSha`]; implies `zstd` |
//!
//! `cargo build --no-default-features` is supported: only [`Level`] and the
//! error type remain.
//!
//! # Cross-implementation compatibility
//!
//! Compressed bytes are **not** guaranteed to be identical across
//! implementations (or even across zstd versions). Only the decoded plaintext
//! is guaranteed. Tests therefore compare round-trips and decode a fixed vector
//! produced by the Go reference implementation, never compressed byte equality.

#![forbid(unsafe_code)]

mod error;
mod level;
#[cfg(feature = "dcz2")]
mod util;

pub use error::{Error, Result};
pub use level::{Level, pick_body_level, pick_delta_level};

#[cfg(feature = "dcz2")]
mod dcz2;
#[cfg(feature = "dcz2")]
mod id;

#[cfg(feature = "dcz2")]
pub use dcz2::{DCZ2_HEADER_LEN, DCZ2_MAGIC, decode_dcz2, encode_dcz2, peek_dcz2_sha256};
#[cfg(feature = "dcz2")]
pub use id::{BaseId, DictSha};

#[cfg(feature = "zstd")]
mod zstd_stream;

#[cfg(feature = "zstd")]
pub use zstd_stream::{StreamDecoder, StreamEncoder, compress, decompress};
