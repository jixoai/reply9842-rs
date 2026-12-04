//! Wire protocol v3 for reply9842.
//!
//! See `docs/wire-v3.md` at the repository root for the normative byte layout.
//!
//! This crate performs no I/O and has no async runtime. It owns:
//! - frame encoding/decoding ([`Frame`], [`FrameType`])
//! - typed hello/request/response/resume/control payloads
//! - primitive field codecs ([`primitives::Reader`], [`primitives::Writer`])
//! - header-block encoding ([`headers`])
//! - feature/flag bit sets and protocol error codes ([`ErrorCode`])
//!
//! Everything is big-endian. A decoder rejects truncated input, lengths that
//! exceed the frame payload, invalid UTF-8 in string fields and trailing bytes
//! in fixed-layout payloads.
//!
//! # Scope
//!
//! The crate is deliberately byte-level only. It does not verify BLAKE3/SHA-256
//! digests, does not enforce negotiated-feature policy, does not filter
//! hop-by-hop headers and does not know about routing. Those checks belong to
//! `r9842-codec`, the client/server state machines and the upper layers.
//!
//! # Conservative reading of the specification
//!
//! Where `docs/wire-v3.md` leaves a value range implicit, this crate rejects
//! values that cannot be represented meaningfully instead of guessing:
//! `RESPONSE_HEAD.status` must be 100–599, `RESUME_INFO.status` must be 0 or
//! 100–599, `ERROR.retryable`, `CANCEL.keep_upstream` and
//! `HELLO_ACK.auth_mode` must be 0 or 1, and a response `body_len` below −1 is
//! rejected. Unknown feature and flag bits are preserved for forward
//! compatibility, with two v3 exceptions the specification states explicitly:
//!
//! - `RESPONSE_HEAD.flags` is reserved and MUST be 0 (§4.4), so any non-zero
//!   value is a frame error. §4.4 is the field-level statement for this byte,
//!   and this crate follows it; §3's "unknown response flag bits are ignored"
//!   cannot be reconciled with a reserved field, so it does not apply here.
//! - Unknown *request* flag bits are rejected by the server with `1003`; this
//!   crate only preserves them so the policy can live in the session layer.
//!
//! # Default decode limits
//!
//! [`DecodePayload::decode_payload`], [`Reader::headers`],
//! [`decode_headers`] and every other convenience decoder apply
//! [`DecodeLimits::default`]: at most 32 MiB of frame payload, a 256 KiB
//! header block and 1024 header lines. Header limits are compared with the
//! declared u32 length before any parsed representation is allocated. Use the
//! `*_with_limits` entry points to tighten (or deliberately relax) the limits.
//!
//! # Encode-side header limits
//!
//! `docs/wire-v3.md` §2 fixes the header block at 256 KiB and 1024 lines and
//! requires both sides to enforce it, so the encoders refuse to emit a block
//! that a conforming peer must reject: [`Writer::headers`],
//! [`encode_headers`] and every typed payload return
//! [`EncodeError::HeaderBlockExceedsLimit`] or [`EncodeError::TooManyHeaders`]
//! before allocating the block. Decoding applies [`DecodeLimits`], which
//! defaults to exactly the same values.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod features;
pub mod frame;
pub mod headers;
pub mod limits;
pub mod messages;
pub mod primitives;

pub use bytes::Bytes;

pub use error::{
    DecodeError, EncodeError, ErrorCode, HeaderError, HeaderPart, RequestStructureError,
    ResumeStructureError,
};
pub use features::{
    AuthMode, Feature, RequestEncoding, RequestFlags, ResponseEncoding, ResponseFlags, ResumeFlags,
    ResumeInfoFlags,
};
pub use frame::{Frame, FrameDirection, FrameType};
pub use headers::{
    Header, Headers, decode_headers, decode_headers_prefix, decode_headers_prefix_with_limits,
    decode_headers_with_limits, encode_headers,
};
pub use limits::{
    DEFAULT_MAX_FRAME, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT,
    DEFAULT_MAX_REQUEST_BYTES, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RESUME_TTL_SECS, DecodeLimits,
    Limits,
};
pub use messages::{
    Cancel, DecodePayload, DeltaMiss, EncodePayload, ErrorFrame, Hello, HelloAck, Ping, Pong,
    Request, ResponseChunk, ResponseEnd, ResponseHead, Resume, ResumeInfo,
};
pub use primitives::{Reader, Writer};

/// Magic bytes at the start of every frame: ASCII `RF98`.
pub const MAGIC: [u8; 4] = *b"RF98";

/// Byte-level frame header version (the byte at offset 4).
pub const WIRE_VERSION: u8 = 3;

/// Protocol version carried inside `HELLO` and `HELLO_ACK` (u16).
pub const PROTOCOL_VERSION: u16 = 3;
