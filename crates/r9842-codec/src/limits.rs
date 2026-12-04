//! Decoder resource limits.
//!
//! The one-shot decoders (`decode_dcz2` and `decompress`) apply both limits
//! from [`DecodeLimits`]: a maximum decoded-output size and a maximum zstd
//! window log. The defaults match `docs/wire-v3.md` §9 (32 MiB decoded body,
//! window log 27 = 128 MiB).
//!
//! The streaming [`StreamDecoder`] only enforces the window limit; it has no
//! output cap of its own. The calling session layer bounds the plaintext it
//! forwards: by `body_len` when `RESPONSE_HEAD` declares one, and by the
//! protocol's `max decoded body` ceiling when `body_len` is `-1` (unknown
//! length, streaming) or before a head arrives. The caller counts produced
//! plaintext and aborts as soon as either bound is crossed; a caller that
//! forwards bytes without counting reopens the unbounded-inflate hole for a
//! response whose length is unknown. Callers that negotiated smaller values
//! (for example the server applying `max_request_bytes`, or a client applying
//! `body_len`) should tighten the one-shot limits with [`DecodeLimits`] instead
//! of relying on the defaults.
//!
//! [`StreamDecoder`]: crate::StreamDecoder

use std::io::Read;

use crate::{Error, Result};

/// Limits applied while decoding untrusted compressed input.
///
/// The defaults are safe for the wire protocol:
///
/// ```
/// let limits = r9842_codec::DecodeLimits::default();
/// assert_eq!(limits.max_output_bytes, 32 * 1024 * 1024);
/// assert_eq!(limits.max_window_log, 27);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum number of plaintext bytes a single decode call may produce.
    pub max_output_bytes: usize,
    /// Maximum accepted zstd window log (`2^log` bytes).
    pub max_window_log: u32,
}

impl DecodeLimits {
    /// Default maximum decoded output: 32 MiB, matching the protocol's
    /// `max decoded body` limit.
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

    /// Default maximum zstd window log: 27 (128 MiB), matching the protocol's
    /// `max zstd window log`.
    pub const DEFAULT_MAX_WINDOW_LOG: u32 = 27;

    /// Creates a limit pair from an output byte cap and a window log cap.
    #[must_use]
    pub const fn new(max_output_bytes: usize, max_window_log: u32) -> Self {
        Self {
            max_output_bytes,
            max_window_log,
        }
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_OUTPUT_BYTES, Self::DEFAULT_MAX_WINDOW_LOG)
    }
}

/// Reads `reader` to EOF, failing with [`Error::OutputTooLarge`] instead of
/// growing the output vector past `limit` bytes.
///
/// On error the partially read `Vec` is dropped, so no partial plaintext is
/// ever returned to the caller.
pub(crate) fn read_to_end_limited<R: Read>(reader: &mut R, limit: usize) -> Result<Vec<u8>> {
    const CHUNK: usize = 32 * 1024;

    let mut out = Vec::new();
    let mut chunk = [0u8; CHUNK];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            return Ok(out);
        }
        if read > limit.saturating_sub(out.len()) {
            return Err(Error::OutputTooLarge { limit });
        }
        out.extend_from_slice(&chunk[..read]);
    }
}
