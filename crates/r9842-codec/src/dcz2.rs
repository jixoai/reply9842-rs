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

use crate::limits::read_to_end_limited;
use crate::{DecodeLimits, DictSha, Error, Level, Result};

/// The eight dcz2 magic bytes (zstd skippable frame with length 32).
pub const DCZ2_MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];

/// Total dcz2 header length: 8-byte magic plus 32-byte SHA-256.
pub const DCZ2_HEADER_LEN: usize = 40;

/// The four zstd frame magic bytes (`0xFD2FB528`, little endian on the wire).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Encodes `body` against `base` into the dcz2 wire format.
///
/// `base` must be non-empty. An empty body is valid and produces a complete
/// (non-empty) zstd frame.
///
/// The returned payload is:
/// `DCZ2_MAGIC || SHA-256(base) || zstd_stream(body, raw_dict = base)`.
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
/// `OutputTooLarge` and `WindowTooLarge` map to `1006 FRAME_TOO_LARGE`;
/// `BadZstdFrame`, `TrailingData`, `DictionaryMismatch` and decode `Io` errors
/// map to `1011 INTEGRITY_MISMATCH` (`docs/wire-v3.md` §7/§8).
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
    if stream.len() < 5 {
        return Err(Error::BadZstdFrame {
            reason: "payload does not contain a zstd frame",
        });
    }
    if stream[..4] != ZSTD_MAGIC {
        return Err(Error::BadZstdFrame {
            reason: "bad zstd frame magic",
        });
    }

    let descriptor = stream[4];

    // Bit 3 is the zstd Reserved_bit. Bit 4 is the Unused_bit, which RFC 8878
    // says decoders must ignore, so it is not checked here.
    if descriptor & 0b0000_1000 != 0 {
        return Err(Error::BadZstdFrame {
            reason: "zstd reserved bit is set",
        });
    }
    if descriptor & 0b0000_0011 != 0 {
        return Err(Error::BadZstdFrame {
            reason: "zstd frame declares a dictionary ID",
        });
    }
    if descriptor & 0b0000_0100 == 0 {
        return Err(Error::BadZstdFrame {
            reason: "zstd frame has no content checksum",
        });
    }

    let single_segment = descriptor & 0b0010_0000 != 0;
    let fcs_flag = descriptor >> 6;
    let mut pos = 5usize;

    // Window_Descriptor is present unless the frame is single-segment. In that
    // case the frame content size doubles as the window size (RFC 8878
    // §3.1.1.1.2).
    let mut window_size = None;
    if !single_segment {
        let Some(&window_descriptor) = stream.get(pos) else {
            return Err(Error::BadZstdFrame {
                reason: "truncated zstd frame header",
            });
        };
        pos += 1;

        let exponent = u32::from(window_descriptor >> 3);
        let mantissa = u64::from(window_descriptor & 0b111);
        let window_base = 1u64 << (10 + exponent);
        window_size = Some(window_base + (window_base / 8) * mantissa);
    }

    let fcs_len = match fcs_flag {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if stream.len() < pos + fcs_len {
        return Err(Error::BadZstdFrame {
            reason: "truncated zstd frame header",
        });
    }

    if single_segment {
        let mut fcs = read_le_u64(&stream[pos..pos + fcs_len]);
        if fcs_len == 2 {
            // Two-byte frame content sizes carry an implicit +256 offset.
            fcs += 256;
        }
        window_size = Some(fcs);
    }

    if let Some(window_size) = window_size {
        let max_window_size = max_window_size(limits.max_window_log);
        if window_size > max_window_size {
            return Err(Error::WindowTooLarge {
                window_size,
                max_window_log: limits.max_window_log,
            });
        }
    }

    Ok(())
}

/// Reads up to eight little-endian bytes into a `u64`.
fn read_le_u64(bytes: &[u8]) -> u64 {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().enumerate() {
        value |= u64::from(byte) << (8 * index);
    }
    value
}

/// Returns the largest window size allowed by `max_window_log`.
fn max_window_size(max_window_log: u32) -> u64 {
    if max_window_log >= 64 {
        u64::MAX
    } else {
        1u64 << max_window_log
    }
}
