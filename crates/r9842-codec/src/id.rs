//! Content identity digests.
//!
//! Two digests with deliberately different types:
//!
//! - [`BaseId`] is BLAKE3-256. It addresses plaintext bodies inside the tunnel
//!   (base lookup, result integrity).
//! - [`DictSha`] is SHA-256. It is the dictionary hash carried in the dcz2
//!   header, per `docs/wire-v3.md` §7.
//!
//! The values are not interchangeable, and the distinct types make accidental
//! mixing a compile error.

use std::fmt;

use crate::util::ShortHex;

/// BLAKE3-256 of a plaintext body, used for internal addressing and integrity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BaseId([u8; 32]);

impl BaseId {
    /// The all-zero id, used on the wire to mean "no base".
    pub const ZERO: Self = Self([0; 32]);

    /// Computes the BLAKE3-256 digest of `bytes`.
    #[must_use]
    pub fn hash(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Wraps an already-computed 32-byte digest.
    #[must_use]
    pub const fn from_array(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the digest bytes.
    #[must_use]
    pub const fn as_array(&self) -> &[u8; 32] {
        &self.0
    }

    /// Returns the digest bytes as a slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns `true` when every byte is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }
}

impl From<[u8; 32]> for BaseId {
    fn from(bytes: [u8; 32]) -> Self {
        Self::from_array(bytes)
    }
}

impl From<BaseId> for [u8; 32] {
    fn from(id: BaseId) -> Self {
        id.0
    }
}

impl AsRef<[u8]> for BaseId {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for BaseId {
    /// Lowercase hex of the first 8 bytes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&ShortHex(&self.0), f)
    }
}

impl fmt::Debug for BaseId {
    /// `BaseId(<first 8 bytes as lowercase hex>)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BaseId({})", ShortHex(&self.0))
    }
}

/// SHA-256 of a dictionary, carried in the dcz2 header.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct DictSha([u8; 32]);

impl DictSha {
    /// The all-zero digest.
    pub const ZERO: Self = Self([0; 32]);

    /// Computes the SHA-256 digest of `bytes`.
    #[must_use]
    pub fn hash(bytes: &[u8]) -> Self {
        use sha2::Digest as _;

        let digest = sha2::Sha256::digest(bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    /// Wraps an already-computed 32-byte digest.
    #[must_use]
    pub const fn from_array(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the digest bytes.
    #[must_use]
    pub const fn as_array(&self) -> &[u8; 32] {
        &self.0
    }

    /// Returns the digest bytes as a slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns `true` when every byte is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }
}

impl From<[u8; 32]> for DictSha {
    fn from(bytes: [u8; 32]) -> Self {
        Self::from_array(bytes)
    }
}

impl From<DictSha> for [u8; 32] {
    fn from(sha: DictSha) -> Self {
        sha.0
    }
}

impl AsRef<[u8]> for DictSha {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for DictSha {
    /// Lowercase hex of the first 8 bytes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&ShortHex(&self.0), f)
    }
}

impl fmt::Debug for DictSha {
    /// `DictSha(<first 8 bytes as lowercase hex>)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DictSha({})", ShortHex(&self.0))
    }
}
