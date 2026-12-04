//! Protocol limits shared by every wire peer.
//!
//! `docs/wire-v3.md` §9 fixes the defaults below. They live in one place so
//! the client, the server and the conformance harness cannot drift apart.
//!
//! [`DecodeLimits`] is the decode-side subset that protects a peer from
//! attacker-controlled length fields: the frame payload budget and the header
//! block budget. Header limits are checked against the *declared* u32 length
//! before any parsed representation is allocated.

/// Default maximum frame payload: 32 MiB (33,554,432 bytes).
///
/// The value is also the document's default `max_frame`; deployments may
/// negotiate a smaller limit in `HELLO`/`HELLO_ACK`.
pub const DEFAULT_MAX_FRAME: u32 = 32 * 1024 * 1024;

/// Default maximum encoded header block: 256 KiB (262,144 bytes).
///
/// The limit covers the `name: value\n` lines only, not the u32 length prefix,
/// and is fixed in v3 (it is not negotiated).
pub const DEFAULT_MAX_HEADER_BLOCK: u32 = 256 * 1024;

/// Default maximum number of header lines in one block: 1024.
pub const DEFAULT_MAX_HEADER_COUNT: u32 = 1024;

/// Default maximum request body: 32 MiB (33,554,432 bytes).
pub const DEFAULT_MAX_REQUEST_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum response plaintext: 32 MiB (33,554,432 bytes).
///
/// This is the **response-side** bound from `docs/wire-v3.md` §7/§9 (`max
/// decoded body`): the plaintext a decoder may produce for one response, after
/// decompression. It is deliberately separate from
/// [`DEFAULT_MAX_REQUEST_BYTES`], which bounds the client's outgoing request
/// body (an *encoded* length on the wire). The two are equal in value but mean
/// different things, so they must not be unified.
///
/// When `RESPONSE_HEAD.body_len` is `>= 0`, the effective limit is the smaller
/// of this ceiling and `body_len`. When `body_len` is `-1` the producer states
/// no length in advance, so only this ceiling applies.
pub const DEFAULT_MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

/// Default resume retention: 600 seconds.
pub const DEFAULT_RESUME_TTL_SECS: u32 = 600;

/// Limits applied while decoding a frame payload.
///
/// [`Default`] returns the v3 defaults (32 MiB frame, 256 KiB header block,
/// 1024 header lines). [`Self::new`] exists for deployments that negotiate a
/// smaller frame limit; the header limits are fixed by the specification but
/// callers may tighten them further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum accepted frame payload length, compared with the u32 length in
    /// the 10-byte frame header before any payload is read.
    pub max_frame: u32,
    /// Maximum accepted header block length in bytes, compared with the
    /// declared u32 length before any header line is parsed or allocated.
    pub max_header_block: u32,
    /// Maximum number of header lines accepted in one block.
    pub max_header_count: u32,
}

impl DecodeLimits {
    /// Creates explicit decode limits.
    #[must_use]
    pub const fn new(max_frame: u32, max_header_block: u32, max_header_count: u32) -> Self {
        Self {
            max_frame,
            max_header_block,
            max_header_count,
        }
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_frame: DEFAULT_MAX_FRAME,
            max_header_block: DEFAULT_MAX_HEADER_BLOCK,
            max_header_count: DEFAULT_MAX_HEADER_COUNT,
        }
    }
}

/// Complete limit set shared by the client and server state machines.
///
/// This mirrors the limits in `docs/wire-v3.md` §9 that both sides must agree
/// on. Decoding uses the subset in [`DecodeLimits`]; `max_request_bytes` and
/// `resume_ttl_secs` are exchanged through `HELLO_ACK` and enforced by the
/// session layer, while `max_response_bytes` is fixed by the specification
/// (only the decoders on the receiving side apply it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum frame payload.
    pub max_frame: u32,
    /// Maximum encoded header block.
    pub max_header_block: u32,
    /// Maximum header lines per block.
    pub max_header_count: u32,
    /// Maximum decoded request body.
    pub max_request_bytes: u64,
    /// Maximum decoded response plaintext (`max decoded body`).
    pub max_response_bytes: u64,
    /// Resume retention in seconds.
    pub resume_ttl_secs: u32,
}

impl Limits {
    /// Returns the decode-side subset of these limits.
    #[must_use]
    pub const fn decode_limits(self) -> DecodeLimits {
        DecodeLimits {
            max_frame: self.max_frame,
            max_header_block: self.max_header_block,
            max_header_count: self.max_header_count,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame: DEFAULT_MAX_FRAME,
            max_header_block: DEFAULT_MAX_HEADER_BLOCK,
            max_header_count: DEFAULT_MAX_HEADER_COUNT,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            resume_ttl_secs: DEFAULT_RESUME_TTL_SECS,
        }
    }
}

impl From<Limits> for DecodeLimits {
    fn from(limits: Limits) -> Self {
        limits.decode_limits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_specification() {
        let limits = Limits::default();
        assert_eq!(limits.max_frame, 32 * 1024 * 1024);
        assert_eq!(limits.max_header_block, 256 * 1024);
        assert_eq!(limits.max_header_count, 1024);
        assert_eq!(limits.max_request_bytes, 32 * 1024 * 1024);
        assert_eq!(limits.max_response_bytes, 32 * 1024 * 1024);
        assert_eq!(limits.resume_ttl_secs, 600);
        assert_eq!(DecodeLimits::from(limits), limits.decode_limits());
        assert_eq!(DecodeLimits::default(), limits.decode_limits());
    }

    #[test]
    fn explicit_limits_are_preserved() {
        let limits = DecodeLimits::new(1024, 2048, 16);
        assert_eq!(limits.max_frame, 1024);
        assert_eq!(limits.max_header_block, 2048);
        assert_eq!(limits.max_header_count, 16);
    }
}
