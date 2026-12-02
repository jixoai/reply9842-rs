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
//! compatibility.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod features;
pub mod frame;
pub mod headers;
pub mod messages;
pub mod primitives;

pub use bytes::Bytes;

pub use error::{
    DecodeError, EncodeError, ErrorCode, HeaderError, HeaderPart, RequestStructureError,
};
pub use features::{
    AuthMode, Feature, RequestEncoding, RequestFlags, ResponseEncoding, ResponseFlags, ResumeFlags,
    ResumeInfoFlags,
};
pub use frame::{Frame, FrameType};
pub use headers::{Header, Headers, decode_headers, decode_headers_prefix, encode_headers};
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

/// Default maximum frame payload: 32 MiB (33,554,432 bytes).
///
/// The value is also the document's default `max_frame`; deployments may
/// negotiate a smaller limit in `HELLO`/`HELLO_ACK`.
pub const DEFAULT_MAX_FRAME: u32 = 32 * 1024 * 1024;
