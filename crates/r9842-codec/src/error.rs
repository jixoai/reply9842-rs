//! Error types.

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
    #[error(transparent)]
    Io(#[from] std::io::Error),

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
    #[cfg(feature = "dcz2")]
    #[error("dcz2 dictionary mismatch: declared {declared}, computed {computed}")]
    DictionaryMismatch {
        /// Hash read from the dcz2 header.
        declared: crate::DictSha,
        /// Hash of the dictionary supplied to the decoder.
        computed: crate::DictSha,
    },
}
