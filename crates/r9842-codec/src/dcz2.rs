//! dcz2: a 40-byte dictionary header followed by exactly one zstd frame.
//!
//! Wire layout (`docs/wire-v3.md` §7):
//!
//! ```text
//! bytes 0..8   5e 2a 4d 18 20 00 00 00
//!              (zstd skippable frame: magic 0x184D2A5E + length 32, little endian)
//! bytes 8..40  SHA-256 of the plaintext base body
//! bytes 40..   zstd stream using that base as a raw content dictionary,
//!              no dictionary ID in the frame header, CRC enabled
//! ```
//!
//! The dictionary is always interpreted as raw content. Encoding uses
//! `ZSTD_CCtx_refPrefix`, which (unlike `ZSTD_CCtx_loadDictionary`) never
//! auto-detects the zstd dictionary magic and never writes a dictionary ID,
//! even if a base body happens to begin with those four bytes. Decoding uses
//! the matching `ZSTD_DCtx_refPrefix`.
//!
//! ## Frame invariants
//!
//! A payload MUST contain exactly one complete zstd frame after the 40-byte
//! header. [`decode_dcz2_with_limits`] parses the zstd frame header and rejects
//! payloads that are header-only, declare a dictionary ID, lack a content
//! checksum, set a reserved bit, or carry trailing bytes (including a second
//! frame). A truncated frame is rejected by the zstd decoder.
//!
//! These are v3 rules. The Go reference implementation's empty-body output has
//! no CRC and can be header-only; both forms are intentionally rejected here,
//! per the compatibility note in `docs/wire-v3.md` §7.
//!
//! ## Integrity
//!
//! [`decode_dcz2`] validates the declared SHA-256 before it touches the zstd
//! stream. On **any** error it returns `Err` and no plaintext; partial decoder
//! output is dropped rather than exposed to the caller.

use std::io::{Cursor, Write as _};

use crate::frame::{enforce_window_limit, parse_frame_header};
use crate::limits::read_to_end_limited;
use crate::{DecodeLimits, DictSha, Error, Level, Result};

/// The eight dcz2 magic bytes (zstd skippable frame with length 32).
pub const DCZ2_MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];

/// Total dcz2 header length: 8-byte magic plus 32-byte SHA-256.
pub const DCZ2_HEADER_LEN: usize = 40;

/// Encodes `body` against `base` into the dcz2 wire format.
///
/// `base` must be non-empty. An empty body is valid and produces a complete
/// (non-empty) zstd frame.
///
/// The returned payload is:
/// `DCZ2_MAGIC || SHA-256(base) || zstd_stream(body, raw_dict = base)`.
///
/// # Declared content size
///
/// The encoder pledges the body's exact length, so the frame carries a
/// `Frame_Content_Size` and zstd switches to its **single-segment** form: the
/// content size doubles as the window, and the window is
/// `min(level's windowLog, ceil(log2(len)))`. Without the pledge the frame
/// declares no content size and writes the compression level's window log
/// verbatim — level 19 says 23 regardless of a one-megabyte body, so every
/// dcz2 decode reserves an 8 MiB window ring for content that fits in one
/// megabyte. `docs/wire-v3.md` §7 allows both shapes; the smaller one is
/// chosen because the decoder's window is the largest single allocation a
/// request can force.
///
/// # Errors
///
/// Returns [`Error::EmptyDictionary`] for an empty `base`, or
/// [`Error::Io`] if zstd fails.
pub fn encode_dcz2(body: &[u8], base: &[u8], level: Level) -> Result<Vec<u8>> {
    if base.is_empty() {
        return Err(Error::EmptyDictionary);
    }

    let mut encoder =
        zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), level.zstd(), base)?;
    encoder.include_checksum(true)?;
    encoder.set_pledged_src_size(Some(body.len() as u64))?;
    encoder.write_all(body)?;
    let compressed = encoder.finish()?;

    let mut out = Vec::with_capacity(DCZ2_HEADER_LEN + compressed.len());
    out.extend_from_slice(&DCZ2_MAGIC);
    out.extend_from_slice(DictSha::hash(base).as_array());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decodes a dcz2 payload using `base` as the dictionary and
/// [`DecodeLimits::default`] resource limits.
///
/// See [`decode_dcz2_with_limits`] for the full contract.
///
/// # Errors
///
/// See [`decode_dcz2_with_limits`].
pub fn decode_dcz2(payload: &[u8], base: &[u8]) -> Result<Vec<u8>> {
    decode_dcz2_with_limits(payload, base, &DecodeLimits::default())
}

/// Decodes a dcz2 payload using `base` as the dictionary.
///
/// The declared header hash is compared with `SHA-256(base)` before any
/// decompression. The zstd frame header is then checked against the v3
/// invariants, and exactly one complete frame is decoded. On any error the
/// function returns `Err` and no plaintext, even if the zstd decoder produced
/// bytes before detecting a CRC failure.
///
/// `limits` bounds both the decoded output and the zstd window. The window
/// limit is applied to the decoder before input is consumed, and the output
/// limit is enforced while reading, so a decompression bomb cannot exhaust
/// memory.
///
/// # Errors
///
/// - [`Error::TruncatedDcz2Header`] when the payload is shorter than 40 bytes.
/// - [`Error::BadDcz2Magic`] when the magic does not match.
/// - [`Error::EmptyDictionary`] when `base` is empty.
/// - [`Error::DictionaryMismatch`] when the header hash differs from `base`.
/// - [`Error::BadZstdFrame`] for a missing/header-only frame, bad zstd magic,
///   set reserved bits, a dictionary ID, a missing content checksum, or a
///   truncated zstd frame header.
/// - [`Error::TrailingData`] when bytes remain after the single zstd frame
///   (including a second frame or zero padding).
/// - [`Error::OutputTooLarge`] / [`Error::WindowTooLarge`] when `limits` is
///   exceeded.
/// - [`Error::Io`] for a truncated frame body, corruption or CRC failures.
///
/// # Protocol mapping
///
/// `OutputTooLarge` and `WindowTooLarge` map to `1006 FRAME_TOO_LARGE`.
/// `BadZstdFrame`, `TrailingData`, `DictionaryMismatch`, `BadDcz2Magic`,
/// `TruncatedDcz2Header` and decode `Io` errors map to `1011
/// INTEGRITY_MISMATCH` (`docs/wire-v3.md` §7/§8). `EmptyDictionary` is a local
/// caller error and never reaches the wire.
pub fn decode_dcz2_with_limits(
    payload: &[u8],
    base: &[u8],
    limits: &DecodeLimits,
) -> Result<Vec<u8>> {
    let (declared, stream) = split_header(payload)?;

    if base.is_empty() {
        return Err(Error::EmptyDictionary);
    }

    let computed = DictSha::hash(base);
    if declared != computed {
        return Err(Error::DictionaryMismatch { declared, computed });
    }

    validate_frame_header(stream, limits)?;

    let mut decoder = zstd::stream::read::Decoder::with_ref_prefix(Cursor::new(stream), base)?;
    decoder.window_log_max(limits.max_window_log)?;
    let mut decoder = decoder.single_frame();

    let out = read_to_end_limited(&mut decoder, limits.max_output_bytes)?;

    // With `single_frame`, zstd stops exactly at the frame footer. Any input
    // left over is an invalid payload: v3 requires exactly one frame.
    let consumed = decoder.get_ref().position() as usize;
    let trailing = stream.len().saturating_sub(consumed);
    if trailing != 0 {
        return Err(Error::TrailingData { trailing });
    }

    Ok(out)
}

/// Reads the SHA-256 from a dcz2 header without decoding the body.
///
/// Useful for diagnostics and for resolving a dictionary before paying for
/// decompression.
///
/// # Errors
///
/// Returns [`Error::TruncatedDcz2Header`] or [`Error::BadDcz2Magic`] when the
/// header itself is malformed.
pub fn peek_dcz2_sha256(payload: &[u8]) -> Result<DictSha> {
    split_header(payload).map(|(sha, _)| sha)
}

fn split_header(payload: &[u8]) -> Result<(DictSha, &[u8])> {
    if payload.len() < DCZ2_HEADER_LEN {
        return Err(Error::TruncatedDcz2Header {
            got: payload.len(),
            needed: DCZ2_HEADER_LEN,
        });
    }

    let mut magic = [0u8; 8];
    magic.copy_from_slice(&payload[..8]);
    if magic != DCZ2_MAGIC {
        return Err(Error::BadDcz2Magic { magic });
    }

    let mut sha = [0u8; 32];
    sha.copy_from_slice(&payload[8..DCZ2_HEADER_LEN]);
    Ok((DictSha::from_array(sha), &payload[DCZ2_HEADER_LEN..]))
}

/// Validates the zstd frame header that starts `stream` against the dcz2
/// invariants and `limits`.
///
/// Only the header is parsed; block data is left to zstd. This is enough to
/// reject every non-conforming frame shape before decompression starts.
fn validate_frame_header(stream: &[u8], limits: &DecodeLimits) -> Result<()> {
    let header = parse_frame_header(stream)?;
    if let Some(reason) = header.dcz2_violation() {
        return Err(Error::BadZstdFrame { reason });
    }
    enforce_window_limit(&header, limits.max_window_log)
}
