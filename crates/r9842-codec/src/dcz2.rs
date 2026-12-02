//! dcz2: a 40-byte dictionary header followed by one zstd stream.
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
//! ## Integrity
//!
//! [`decode_dcz2`] validates the declared SHA-256 before it touches the zstd
//! stream. On **any** error it returns `Err` and no plaintext; partial decoder
//! output is dropped rather than exposed to the caller.

use std::io::{Cursor, Read as _, Write as _};

use crate::{DictSha, Error, Level, Result};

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

/// Decodes a dcz2 payload using `base` as the dictionary.
///
/// The declared header hash is compared with `SHA-256(base)` before any
/// decompression. On any error the function returns `Err` and no plaintext,
/// even if the zstd decoder produced bytes before detecting a CRC failure.
///
/// # Errors
///
/// - [`Error::TruncatedDcz2Header`] when the payload is shorter than 40 bytes.
/// - [`Error::BadDcz2Magic`] when the magic does not match.
/// - [`Error::EmptyDictionary`] when `base` is empty.
/// - [`Error::DictionaryMismatch`] when the header hash differs from `base`.
/// - [`Error::Io`] for zstd framing, corruption or CRC failures.
pub fn decode_dcz2(payload: &[u8], base: &[u8]) -> Result<Vec<u8>> {
    let (declared, stream) = split_header(payload)?;

    if base.is_empty() {
        return Err(Error::EmptyDictionary);
    }

    let computed = DictSha::hash(base);
    if declared != computed {
        return Err(Error::DictionaryMismatch { declared, computed });
    }

    let mut decoder = zstd::stream::read::Decoder::with_ref_prefix(Cursor::new(stream), base)?;
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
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
