//! Compression and content identity for reply9842.
//!
//! This crate is deliberately free of sockets, frames and async runtimes. It
//! owns three things:
//!
//! - **Content identity** ([`BaseId`], [`DictSha`]): BLAKE3-256 is used for
//!   internal addressing and integrity; SHA-256 identifies the dictionary in
//!   the dcz2 header. [`BaseId`] is gated by the `identity` feature, [`DictSha`]
//!   by `dcz2`.
//! - **dcz2** (`dcz2` feature, enabled by default): the 40-byte dcz2 header
//!   followed by exactly one zstd frame compressed against a raw content
//!   dictionary with no dictionary ID in the frame header and CRC enabled.
//! - **Plain zstd** (`zstd` feature, enabled by default): one-shot
//!   [`compress`]/[`decompress`] plus streaming [`StreamEncoder`] /
//!   [`StreamDecoder`] wrappers. The encoder exposes [`StreamEncoder::flush`],
//!   which ends the current zstd block so a decoder can consume the plaintext
//!   written so far; this is what the SSE downlink uses on its 4 KiB / 200 ms
//!   flush policy.
//!
//! See `docs/wire-v3.md` §7 for the normative wire layout.
//!
//! # Decode limits
//!
//! [`decode_dcz2`] and [`decompress`] apply [`DecodeLimits::default`]: at most
//! 32 MiB of decoded plaintext and a zstd window log of at most 27 (128 MiB).
//! Exceeding either limit is an error, never a partial `Vec`. Callers that
//! negotiated a smaller bound (the server's `max_request_bytes`, a client's
//! `body_len`) should use [`decode_dcz2_with_limits`] /
//! [`decompress_with_limits`].
//!
//! dcz2 additionally enforces exactly one complete zstd frame per payload:
//! header-only payloads, truncated frames, concatenated frames and trailing
//! bytes are rejected. These rules come from `docs/wire-v3.md` §7.
//!
//! # Feature gates
//!
//! | feature | default | enables |
//! |---|---|---|
//! | `identity` | yes | [`BaseId`] (BLAKE3-256) |
//! | `zstd` | yes | plain zstd, [`DecodeLimits`] |
//! | `dcz2` | yes | dcz2, [`DictSha`]; implies `identity` and `zstd` |
//!
//! `cargo build --no-default-features` is supported: only [`Level`] and the
//! error type remain. `--no-default-features --features identity` keeps
//! [`BaseId`] without pulling in zstd or SHA-256.
//!
//! # Cross-implementation compatibility
//!
//! Compressed bytes are **not** guaranteed to be identical across
//! implementations (or even across zstd versions). Only the decoded plaintext
//! is guaranteed. Tests therefore compare round-trips and decode fixed vectors
//! produced by the Go reference implementation, never compressed byte equality.

#![forbid(unsafe_code)]

mod error;
mod level;
#[cfg(any(feature = "identity", feature = "dcz2"))]
mod util;

pub use error::{Error, Result};
pub use level::{Level, pick_body_level, pick_delta_level};

#[cfg(feature = "identity")]
mod id;
#[cfg(feature = "identity")]
pub use id::BaseId;

#[cfg(feature = "dcz2")]
mod dict_sha;
#[cfg(feature = "dcz2")]
pub use dict_sha::DictSha;

#[cfg(feature = "zstd")]
mod limits;
#[cfg(feature = "zstd")]
pub use limits::DecodeLimits;

#[cfg(feature = "dcz2")]
mod dcz2;
#[cfg(feature = "dcz2")]
pub use dcz2::{
    DCZ2_HEADER_LEN, DCZ2_MAGIC, decode_dcz2, decode_dcz2_with_limits, encode_dcz2,
    peek_dcz2_sha256,
};

#[cfg(feature = "zstd")]
mod zstd_stream;

#[cfg(feature = "zstd")]
pub use zstd_stream::{StreamDecoder, StreamEncoder, compress, decompress, decompress_with_limits};
