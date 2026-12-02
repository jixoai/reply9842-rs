//! Error types.
//!
//! # Protocol mapping
//!
//! `docs/wire-v3.md` §7/§8 maps these errors onto wire `ERROR` codes. The
//! session layer owns the actual mapping; the table below is the intended one:
//!
//! | error | wire code |
//! |---|---|
//! | [`Error::OutputTooLarge`], [`Error::WindowTooLarge`] | `1006 FRAME_TOO_LARGE` |
//! | [`Error::BadZstdFrame`], [`Error::TrailingData`] | `1011 INTEGRITY_MISMATCH` |
//! | [`Error::DictionaryMismatch`] | `1011 INTEGRITY_MISMATCH` |
//! | [`Error::BadDcz2Magic`], [`Error::TruncatedDcz2Header`] | `1011 INTEGRITY_MISMATCH` (dcz header mismatch) |
//! | [`Error::Io`] from a decoder (truncated frame, corrupt block, CRC failure) | `1011 INTEGRITY_MISMATCH` |
//!
//! The rule of thumb is: *resource limits* (output size, window log) are the
//! only `1006` cases; everything about the compressed input itself — bad or
//! truncated frames, trailing bytes, checksum/hash failures, a bad dcz2 magic
//! or a short dcz2 header — is `1011`. [`Error::EmptyDictionary`] and encoder
//! `Io` errors never reach the wire: they are local caller/configuration
//! errors, rejected before a frame is built or while spooling to disk.
//!
//! Frame-level problems are deliberately *not* folded into [`Error::Io`], so
//! conformance tests and metrics can distinguish them.

use thiserror::Error;

/// Result alias for codec operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by the codec crate.
///
/// Variants that only exist for one wire format are feature-gated so that
/// `--no-default-features` builds stay meaningful.
#[derive(Debug, Error)]
pub enum Error {
    /// An underlying I/O or zstd operation failed.
    ///
    /// Decoder errors such as `incomplete frame`, corrupt blocks and checksum
    /// mismatches surface here; the protocol layer maps them to
    /// `1011 INTEGRITY_MISMATCH`.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// The zstd framing is invalid or violates the dcz2 invariants.
    ///
    /// This covers a missing/short frame, bad frame magic, set reserved bits,
    /// a declared dictionary ID, a missing content checksum, and a truncated
    /// frame header. The plain zstd decoders raise the frame-shape subset; the
    /// dcz2 decoder additionally raises the invariant subset. The protocol
    /// layer maps it to `1011 INTEGRITY_MISMATCH`.
    #[cfg(feature = "zstd")]
    #[error("invalid zstd frame: {reason}")]
    BadZstdFrame {
        /// Short static description of the violated invariant.
        reason: &'static str,
    },

    /// Bytes remain after the single zstd frame that the payload must contain.
    ///
    /// This includes a second frame, zero padding and any other trailing
    /// bytes. The protocol layer maps it to `1011 INTEGRITY_MISMATCH`.
    #[cfg(feature = "zstd")]
    #[error("{trailing} trailing bytes after the zstd frame")]
    TrailingData {
        /// Number of bytes left after the frame ended.
        trailing: usize,
    },

    /// Decoding would produce more plaintext than the configured limit.
    ///
    /// The decoded output is discarded; no partial plaintext is returned. The
    /// protocol layer maps it to `1006 FRAME_TOO_LARGE`.
    #[cfg(feature = "zstd")]
    #[error("decoded output exceeds the configured limit of {limit} bytes")]
    OutputTooLarge {
        /// Maximum decoded bytes the call was allowed to produce.
        limit: usize,
    },

    /// The zstd frame declares a window larger than the configured limit.
    ///
    /// Raised by `decompress`/`decompress_with_limits`/`StreamDecoder` when the
    /// first frame's header declares an oversized window, and by the dcz2
    /// decoder for the single frame it requires. Without this check zstd
    /// reports the same condition as an opaque [`Error::Io`]. The protocol
    /// layer maps it to `1006 FRAME_TOO_LARGE`.
    #[cfg(feature = "zstd")]
    #[error("zstd frame window of {window_size} bytes exceeds 2^{max_window_log}")]
    WindowTooLarge {
        /// Window size declared by the frame, in bytes.
        window_size: u64,
        /// Maximum accepted window log.
        max_window_log: u32,
    },

    /// The payload is shorter than the 40-byte dcz2 header.
    #[cfg(feature = "dcz2")]
    #[error("dcz2 payload is {got} bytes, shorter than the {needed}-byte header")]
    TruncatedDcz2Header {
        /// Actual payload length.
        got: usize,
        /// Required header length, always [`crate::DCZ2_HEADER_LEN`].
        needed: usize,
    },

    /// The payload does not start with the dcz2 magic.
    #[cfg(feature = "dcz2")]
    #[error("bad dcz2 magic: {magic:02x?}")]
    BadDcz2Magic {
        /// The eight bytes found where the magic was expected.
        magic: [u8; 8],
    },

    /// A dcz2 operation was given an empty dictionary.
    #[cfg(feature = "dcz2")]
    #[error("dcz2 requires a non-empty dictionary")]
    EmptyDictionary,

    /// The SHA-256 declared in the dcz2 header does not match the dictionary.
    ///
    /// The protocol layer maps it to `1011 INTEGRITY_MISMATCH`.
    #[cfg(feature = "dcz2")]
    #[error("dcz2 dictionary mismatch: declared {declared}, computed {computed}")]
    DictionaryMismatch {
        /// Hash read from the dcz2 header.
        declared: crate::DictSha,
        /// Hash of the dictionary supplied to the decoder.
        computed: crate::DictSha,
    },
}
