//! Feature negotiation bits, per-frame flag bits and encoding/auth enums.
//!
//! Feature and flag values are raw `u32`/`u8` wire values wrapped in newtypes.
//! Unknown bits are preserved: a newer peer may set bits this version does not
//! understand, and policy (which bits are acceptable) belongs to the upper
//! layer.

use std::fmt;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign};

macro_rules! define_bits {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$flag_meta:meta])*
                $flag:ident = $value:expr,
            )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
        $vis struct $name(u32);

        impl $name {
            /// No bits set.
            pub const NONE: Self = Self(0);

            $(
                $(#[$flag_meta])*
                pub const $flag: Self = Self($value);
            )*

            /// Wraps raw bits, preserving unknown ones.
            #[must_use]
            pub const fn from_bits(bits: u32) -> Self {
                Self(bits)
            }

            /// Returns the raw bits.
            #[must_use]
            pub const fn bits(self) -> u32 {
                self.0
            }

            /// Returns `true` when no bit is set.
            #[must_use]
            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            /// Returns `true` when every bit of `other` is set in `self`.
            ///
            /// Every value contains [`Self::NONE`].
            #[must_use]
            pub const fn contains(self, other: Self) -> bool {
                (self.0 & other.0) == other.0
            }

            /// Returns `true` when at least one bit of `other` is set in `self`.
            #[must_use]
            pub const fn intersects(self, other: Self) -> bool {
                (self.0 & other.0) != 0
            }

            /// Set union.
            #[must_use]
            pub const fn union(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }

            /// Set intersection.
            #[must_use]
            pub const fn intersection(self, other: Self) -> Self {
                Self(self.0 & other.0)
            }

            /// Bits in `self` that are not in `other`.
            #[must_use]
            pub const fn difference(self, other: Self) -> Self {
                Self(self.0 & !other.0)
            }

            /// Adds the bits of `other`.
            pub fn insert(&mut self, other: Self) {
                self.0 |= other.0;
            }

            /// Removes the bits of `other`.
            pub fn remove(&mut self, other: Self) {
                self.0 &= !other.0;
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "(0x{:08x})"), self.0)
            }
        }

        impl From<u32> for $name {
            fn from(bits: u32) -> Self {
                Self(bits)
            }
        }

        impl From<$name> for u32 {
            fn from(bits: $name) -> Self {
                bits.0
            }
        }

        impl BitOr for $name {
            type Output = Self;

            fn bitor(self, rhs: Self) -> Self {
                self.union(rhs)
            }
        }

        impl BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: Self) {
                self.insert(rhs);
            }
        }

        impl BitAnd for $name {
            type Output = Self;

            fn bitand(self, rhs: Self) -> Self {
                self.intersection(rhs)
            }
        }

        impl BitAndAssign for $name {
            fn bitand_assign(&mut self, rhs: Self) {
                self.0 &= rhs.0;
            }
        }

        impl BitXor for $name {
            type Output = Self;

            fn bitxor(self, rhs: Self) -> Self {
                Self(self.0 ^ rhs.0)
            }
        }

        impl BitXorAssign for $name {
            fn bitxor_assign(&mut self, rhs: Self) {
                self.0 ^= rhs.0;
            }
        }
    };
}

define_bits! {
    /// Feature bits negotiated per connection (TCP) or per stream (QUIC).
    pub struct Feature {
        /// 0x01 `DELTA`: client may send `encoding=dcz2`.
        DELTA = 0x01,
        /// 0x02 `DOWNLINK_ZSTD`: server may compress response chunks.
        DOWNLINK_ZSTD = 0x02,
        /// 0x04 `RESUME`: server retains responses for resume/replay.
        RESUME = 0x04,
        /// 0x08 `IDEMPOTENT_REPLAY`: replay by `idem_key` is allowed.
        IDEMPOTENT_REPLAY = 0x08,
    }
}

impl Feature {
    /// The AI-SSE optimization group: `DELTA | DOWNLINK_ZSTD | RESUME`.
    pub const AI_SSE: Self = Self(Self::DELTA.0 | Self::DOWNLINK_ZSTD.0 | Self::RESUME.0);
}

define_bits! {
    /// Per-request flags (`REQUEST.flags`).
    pub struct RequestFlags {
        /// 0x01 `ACCEPT_DOWN_ZSTD`: this response may be compressed.
        ACCEPT_DOWN_ZSTD = 0x01,
        /// 0x02 `RESUME_ENABLED`: server may retain the response.
        RESUME_ENABLED = 0x02,
        /// 0x04 `IDEMPOTENT_REPLAY`: allow replay/attachment by `idem_key`.
        IDEMPOTENT_REPLAY = 0x04,
        /// 0x08 `STREAM_EXPECTED`: caller expects a streaming response.
        STREAM_EXPECTED = 0x08,
    }
}

define_bits! {
    /// Per-response flags (`RESPONSE_HEAD.flags`).
    ///
    /// Reserved in v3: every bit must be zero (`docs/wire-v3.md` §4.4). This
    /// type carries no defined bits and exists only to type the wire field.
    /// Response compression is described solely by [`ResponseEncoding`] in
    /// `RESPONSE_HEAD.encoding`.
    ///
    /// The `from_bits` constructor keeps raw bits for diagnostics, but the
    /// `RESPONSE_HEAD` codec rejects any non-zero value on both sides:
    /// [`crate::DecodeError::ReservedFlagsNonZero`] when decoding and
    /// [`crate::EncodeError::InvalidValue`] when encoding. A v3 peer must
    /// therefore treat a non-zero response flag as a frame error, not as a
    /// forward-compatibility hint.
    pub struct ResponseFlags {}
}

define_bits! {
    /// Flags on a `RESUME` request. Bit 0x01 mirrors
    /// [`RequestFlags::ACCEPT_DOWN_ZSTD`].
    pub struct ResumeFlags {
        /// 0x01 `ACCEPT_DOWN_ZSTD`: the resumed response may be compressed.
        ACCEPT_DOWN_ZSTD = 0x01,
    }
}

define_bits! {
    /// Flags on `RESUME_INFO`.
    pub struct ResumeInfoFlags {
        /// 0x01 `COMPRESSED`: the retained stream is zstd-compressed.
        COMPRESSED = 0x01,
        /// 0x02 `COMPLETE`: the retained response is already complete.
        COMPLETE = 0x02,
    }
}

/// Request body encoding (`REQUEST.encoding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum RequestEncoding {
    /// 0: identity, body is sent as-is.
    Identity = 0,
    /// 1: standard zstd frame.
    Zstd = 1,
    /// 2: dcz2 delta against the body identified by `base_id`.
    Dcz2 = 2,
}

impl RequestEncoding {
    /// Parses the wire byte, returning `None` for unknown values.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Identity),
            1 => Some(Self::Zstd),
            2 => Some(Self::Dcz2),
            _ => None,
        }
    }

    /// Returns the wire byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Response body encoding (`RESPONSE_HEAD.encoding`).
///
/// This is the single authority for response compression; there is no
/// duplicate `COMPRESSED` flag in v3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum ResponseEncoding {
    /// 0: identity.
    Identity = 0,
    /// 1: the concatenated chunk payloads form one zstd stream.
    Zstd = 1,
    /// 2: identity bytes served from the idempotency region, not the upstream.
    ///
    /// This answers "how do I decode these chunks" *and* "where did they come
    /// from": the chunk payloads are plaintext, exactly as
    /// [`Identity`](Self::Identity), but no upstream call produced this
    /// response — the server answered a repeated `idem_key` from the retained
    /// body (`docs/wire-v3.md` §6).
    ///
    /// # Why one byte can carry both facts
    ///
    /// Only because the retained region is **plaintext-only** by design: the
    /// Rust server stores upstream body bytes verbatim (`idem.rs`: "the body
    /// is always plaintext"), and no response is ever compressed on the way
    /// in. `Replay` therefore can never be asked to describe compressed
    /// bytes, and a client that treats `2` as identity decodes correctly.
    ///
    /// **This is the condition under which the design breaks.** If a
    /// compressed response path (such as `DOWNLINK_ZSTD`) ever retains
    /// zstd-encoded bodies, then "served from the replay region" and "the
    /// chunks are a zstd stream" become two independent facts, and this
    /// single byte cannot express both. At that point replay must move to a
    /// `RESPONSE_HEAD.flags` bit and `encoding` must go back to answering
    /// only "how do I decode". Do not add a `ReplayZstd = 3` instead: that
    /// multiplies the value set by every future encoding.
    ///
    /// `DOWNLINK_ZSTD` is implemented as of #16 and the condition is still
    /// **not** met: compression happens at the wire-writing layer
    /// (`r9842-server/src/downlink.rs`), after the bytes leave the buffer, so
    /// the region keeps storing plaintext and a replayed response is declared
    /// `Replay` with plaintext chunks even when the client negotiated and
    /// requested zstd. Serving a replayed body compressed would make both
    /// facts true at once and require the flags-bit change above; it is
    /// deliberately not done.
    Replay = 2,
}

impl ResponseEncoding {
    /// Parses the wire byte, returning `None` for unknown values.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Identity),
            1 => Some(Self::Zstd),
            2 => Some(Self::Replay),
            _ => None,
        }
    }

    /// Returns the wire byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Authentication mode advertised by the server (`HELLO_ACK.auth_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum AuthMode {
    /// 0: anonymous access is allowed (loopback/trusted deployments).
    Anonymous = 0,
    /// 1: a token is required and was verified.
    TokenRequired = 1,
}

impl AuthMode {
    /// Parses the wire byte, returning `None` for unknown values.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Anonymous),
            1 => Some(Self::TokenRequired),
            _ => None,
        }
    }

    /// Returns the wire byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_group_and_ops() {
        assert_eq!(Feature::AI_SSE.bits(), 0x07);
        assert!(Feature::AI_SSE.contains(Feature::DELTA));
        assert!(Feature::AI_SSE.contains(Feature::DOWNLINK_ZSTD));
        assert!(Feature::AI_SSE.contains(Feature::RESUME));
        assert!(!Feature::AI_SSE.contains(Feature::IDEMPOTENT_REPLAY));
        assert_eq!(
            Feature::DELTA | Feature::IDEMPOTENT_REPLAY,
            Feature::from_bits(0x09)
        );
        assert_eq!(
            Feature::from_bits(0xff).intersection(Feature::AI_SSE),
            Feature::AI_SSE
        );
        assert_eq!(
            Feature::from_bits(0x0f).difference(Feature::AI_SSE),
            Feature::IDEMPOTENT_REPLAY
        );
        assert!(Feature::from_bits(0x09).intersects(Feature::DELTA));
        assert!(!Feature::NONE.intersects(Feature::DELTA));
        assert!(Feature::from_bits(0x8000_0000).contains(Feature::from_bits(0x8000_0000)));
    }

    #[test]
    fn flag_values_match_specification() {
        assert_eq!(RequestFlags::ACCEPT_DOWN_ZSTD.bits(), 0x01);
        assert_eq!(RequestFlags::RESUME_ENABLED.bits(), 0x02);
        assert_eq!(RequestFlags::IDEMPOTENT_REPLAY.bits(), 0x04);
        assert_eq!(RequestFlags::STREAM_EXPECTED.bits(), 0x08);
        assert_eq!(ResponseFlags::NONE.bits(), 0);
        assert_eq!(ResponseFlags::from_bits(0xffff_ffff).bits(), 0xffff_ffff);
        assert_eq!(ResumeFlags::ACCEPT_DOWN_ZSTD.bits(), 0x01);
        assert_eq!(ResumeInfoFlags::COMPRESSED.bits(), 0x01);
        assert_eq!(ResumeInfoFlags::COMPLETE.bits(), 0x02);
    }

    #[test]
    fn unknown_bits_are_preserved() {
        let bits = 0xdead_beef;
        assert_eq!(Feature::from_bits(bits).bits(), bits);
        assert_eq!(u32::from(Feature::from_bits(bits)), bits);
    }

    #[test]
    fn encoding_and_auth_values() {
        for (value, encoding) in [
            (0, RequestEncoding::Identity),
            (1, RequestEncoding::Zstd),
            (2, RequestEncoding::Dcz2),
        ] {
            assert_eq!(RequestEncoding::from_u8(value), Some(encoding));
            assert_eq!(encoding.as_u8(), value);
        }
        assert_eq!(RequestEncoding::from_u8(3), None);

        assert_eq!(
            ResponseEncoding::from_u8(0),
            Some(ResponseEncoding::Identity)
        );
        assert_eq!(ResponseEncoding::from_u8(1), Some(ResponseEncoding::Zstd));
        assert_eq!(ResponseEncoding::from_u8(2), Some(ResponseEncoding::Replay));
        assert_eq!(ResponseEncoding::from_u8(3), None);
        assert_eq!(ResponseEncoding::Replay.as_u8(), 2);

        assert_eq!(AuthMode::from_u8(0), Some(AuthMode::Anonymous));
        assert_eq!(AuthMode::from_u8(1), Some(AuthMode::TokenRequired));
        assert_eq!(AuthMode::from_u8(2), None);
    }
}
